use std::sync::Arc;

use rift_core::ProjectPath;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::read::Language;
use rift_syntax::{SyntaxDocument, SyntaxLimits, SyntaxSource, registry};

use crate::{
    ExactPackageLimits, IndexedFile, ModulePlacementInput, OverlaidResolution, PackageSource,
    WorkspaceSemantics,
};

use crate::source::tests::{captured_source, compared_bodies};

mod ecmascript_kept;
mod module_names;
mod placed_tree;
mod python_errors;
mod python_replay;
mod rust_errors;
mod rust_imports;
mod rust_manifests;
mod rust_member_types;
mod rust_rows;
mod typescript_configurations;

fn assert_same_uses(left: &WorkspaceSemantics, right: &WorkspaceSemantics) {
    assert_eq!(left.modules, right.modules);
    assert_eq!(
        left.static_uses()
            .map(|used| (left.use_owner(&used), used))
            .collect::<Vec<_>>(),
        right
            .static_uses()
            .map(|used| (right.use_owner(&used), used))
            .collect::<Vec<_>>()
    );
}

fn source() -> IndexedFile {
    source_file("src/lib.rs", "pub fn start() {}")
}

fn source_file(path: &str, text: &str) -> IndexedFile {
    source_file_with_key(path, text, crate::test_capture::static_key(text))
}

/// The file as the local index holds it: without the local names and the parameters, which
/// only the index of a package keeps.
fn local_file(path: &str, text: &str) -> IndexedFile {
    let key = crate::test_capture::static_key(text);
    file_of(path, text, key, SyntaxDocument::without_package_bindings)
}

/// One file for each text, as `parse` holds it.
fn files_by_text<'text>(
    texts: impl IntoIterator<Item = &'text str>,
    parse: impl Fn(&str) -> IndexedFile,
) -> std::collections::BTreeMap<&'text str, IndexedFile> {
    let files = texts.into_iter().map(|text| (text, parse(text)));
    files.collect()
}

fn source_file_with_key(path: &str, text: &str, key: rift_core::FileKey) -> IndexedFile {
    file_of(path, text, key, std::convert::identity)
}

fn file_of(
    path: &str,
    text: &str,
    fixture_file_key_1: rift_core::FileKey,
    held: impl Fn(SyntaxDocument) -> SyntaxDocument,
) -> IndexedFile {
    let path = ProjectPath::new(path).expect("source path");
    let extension = path.as_str().rsplit_once('.').expect("source extension").1;
    let syntax = registry::provider_for_extension(extension)
        .expect("syntax provider")
        .analyze(
            SyntaxSource {
                path: &path,
                text,
                identity: Some(&fixture_file_key_1),
            },
            SyntaxLimits::default(),
        )
        .expect("source syntax");
    IndexedFile::new(
        path,
        Arc::new(text.to_owned()),
        fixture_file_key_1,
        false,
        held(syntax),
    )
}

fn static_project(
    files: &[&IndexedFile],
    revision: u64,
    previous: Option<&WorkspaceSemantics>,
) -> WorkspaceSemantics {
    project_with_metadata(files, &[], revision, previous)
}

fn project_with_metadata(
    files: &[&IndexedFile],
    metadata: &[PackageSource<'_>],
    revision: u64,
    previous: Option<&WorkspaceSemantics>,
) -> WorkspaceSemantics {
    project_prepared_by(files, metadata, revision, (previous, None))
}

/// Builds the project after `previous`, preparing its Rust modules from `prepared`, when
/// it names a publication, in place of `previous`.
fn project_prepared_by(
    files: &[&IndexedFile],
    metadata: &[PackageSource<'_>],
    revision: u64,
    (previous, prepared): (Option<&WorkspaceSemantics>, Option<&WorkspaceSemantics>),
) -> WorkspaceSemantics {
    let followed = Followed {
        previous,
        prepared,
        overlaid: None,
        room: None,
    };
    project_following(files, metadata, revision, followed)
}

/// The publications one build of a project follows.
#[derive(Clone, Copy)]
struct Followed<'a> {
    previous: Option<&'a WorkspaceSemantics>,
    /// The one its Rust modules are prepared from, when it is not `previous`.
    prepared: Option<&'a WorkspaceSemantics>,
    /// Set for the tree of an overlay, with the files it answers for in any case.
    overlaid: Option<(
        OverlaidResolution<'a>,
        &'a std::collections::BTreeSet<ProjectPath>,
    )>,
    /// The bytes its recorded passes may take, when they are not the usual ones.
    room: Option<usize>,
}

fn project_following(
    files: &[&IndexedFile],
    metadata: &[PackageSource<'_>],
    revision: u64,
    followed: Followed<'_>,
) -> WorkspaceSemantics {
    let previous = followed.previous;
    let language = Language::from_identity_segment("javascript").expect("JavaScript language");
    let sources = files
        .iter()
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()))
        .collect::<Vec<_>>();
    let metadata_keys = metadata
        .iter()
        .map(|source| {
            source
                .identity()
                .cloned()
                .unwrap_or_else(|| crate::test_capture::captured_key(source.text()))
        })
        .collect::<Vec<_>>();
    let metadata = metadata
        .iter()
        .zip(&metadata_keys)
        .map(|(source, key)| source.with_identity(key))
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
    .with_module_preparation_of(followed.prepared)
    .with_overlaid(followed.overlaid.map(|(overlaid, _)| overlaid))
    .with_resolution_paths(followed.overlaid.map(|(_, paths)| paths))
    .with_retained_bytes_max(followed.room);
    WorkspaceSemantics::prepare_captured_project_facts_after(input, files, revision, previous)
        .expect("captured admission")
        .build(previous.map(WorkspaceSemantics::graph))
        .expect("captured static semantics")
        .semantics
}

#[test]
fn new_forwarder_reaches_an_unchanged_file_with_no_export_bindings() {
    let target = source_file("target.ts", "const local = 42;");
    let before = source_file("index.ts", "export * as forwarded from './missing.js';");
    let after = source_file("index.ts", "export * as forwarded from './target.js';");
    assert!(
        target
            .syntax()
            .export_bindings()
            .unwrap_or_default()
            .is_empty()
    );
    let first = static_project(&[&target, &before], 1, None);
    let namespace = first
        .typescript_module_cache
        .as_ref()
        .expect("local namespace");
    assert!(
        namespace
            .reexport_work(target.path(), target.syntax_facts())
            .and_then(std::sync::OnceLock::get)
            .is_some()
    );
    let warm = static_project(&[&after, &target], 2, Some(&first));
    let cold = static_project(&[&after, &target], 2, None);
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_eq!(warm.graph().edges(), cold.graph().edges());
    let has_forwarder = |view: &WorkspaceSemantics| {
        view.static_uses().any(|used| {
            used.kind == rift_protocol::read::EdgeKind::Aliases
                && view.use_owner(&used).is_some_and(|owner| owner.as_str().ends_with("index#forwarded"))
                && matches!(&used.target, rift_provider::NormalizedTarget::Symbol(to) if to.as_str().ends_with("/target"))
        })
    };
    assert!(!has_forwarder(&first));
    assert!(has_forwarder(&warm));
}

/// Another file can hold the identity of an alias when it augments the module of the alias.
#[test]
fn aliases_are_compared_with_the_files_of_their_modules_alone() {
    let target = source_file("target.ts", "export const value = 1;");
    let plain = ["a.ts", "b.ts", "c.ts"].map(|path| source_file(path, "export function own() {}"));
    let index = source_file(
        "index.ts",
        "export { value as shown, value as Claimed } from './target';",
    );
    let augments = source_file(
        "augments.ts",
        "import './index';\ndeclare module './index' { interface Claimed { size: number } }",
    );
    let aliases = |view: &WorkspaceSemantics| {
        let aliases = view.captured_sources.files[index.path()]
            .placement
            .aliases();
        aliases
            .iter()
            .map(|alias| alias.name.clone())
            .collect::<Vec<_>>()
    };
    let compared = || crate::static_resolution::CLAIMS_READ.take();

    let mut files = vec![&target, &index];
    files.extend(&plain);
    compared();
    let alone = static_project(&files, 1, None);
    assert_eq!(aliases(&alone), ["shown", "Claimed"]);
    assert_eq!(compared(), 1, "the module of the aliases");

    files.push(&augments);
    for previous in [None, Some(&alone)] {
        let augmented = static_project(&files, 2, previous);
        assert_eq!(aliases(&augmented), ["shown"]);
        assert_eq!(
            compared(),
            2,
            "the module of the aliases and the file that augments it"
        );
    }
}

/// A name of an index file asks the modules that export it, not every module the file passes
/// on. Two modules that export one name give none.
#[test]
fn a_reexported_name_asks_the_modules_that_export_it() {
    const MODULES: usize = 40;
    let mut files = (0..MODULES)
        .map(|at| {
            let twice = if at < 2 {
                "export const twice = 1;"
            } else {
                ""
            };
            let source = format!("export const value{at} = 1; {twice}");
            source_file(&format!("module{at}.ts"), &source)
        })
        .collect::<Vec<_>>();
    let stars = (0..MODULES)
        .map(|at| format!("export * from './module{at}';\n"))
        .collect::<Vec<_>>();
    files.push(source_file("index.ts", &stars.concat()));
    files.push(source_file("outer.ts", "export * from './index';"));
    crate::static_resolution::STARS_ASKED.take();
    let view = static_project(&files.iter().collect::<Vec<_>>(), 1, None);
    let asked = crate::static_resolution::STARS_ASKED.take();
    let mut expected = (0..MODULES)
        .map(|at| format!("value{at}"))
        .collect::<Vec<_>>();
    expected.sort();
    for file in &files[MODULES..] {
        let aliases = view.captured_sources.files[file.path()].placement.aliases();
        let mut names = aliases
            .iter()
            .map(|alias| alias.name.clone())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, expected, "{}", file.path());
    }
    assert!(asked < 10 * MODULES, "{asked} stars for {MODULES} names");
}

#[test]
fn rust_namespace_reuses_checked_inputs_across_ecmascript_edits() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::rust_namespace_reuses_checked_inputs_across_ecmascript_edits"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_2 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::rust_namespace_reuses_checked_inputs_across_ecmascript_edits"
        )
        .to_owned(),
        "2".to_owned(),
        "source".to_owned(),
    );

    let lib = source_file(
        "src/lib.rs",
        "mod helper; pub fn start() { helper::ready(); }",
    );
    let helper = source_file("src/helper.rs", "pub fn ready() {}");
    let before = source_file("index.ts", "export function initial() {}");
    let after = source_file("index.ts", "export function updated() {}");
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let original = [
        PackageSource::new(&manifest, "[package]\nname = 'first'\nversion = '0.1.0'")
            .with_identity(&fixture_file_key_1),
    ];
    let changed = [
        PackageSource::new(&manifest, "[package]\nname = 'second'\nversion = '0.1.0'")
            .with_identity(&fixture_file_key_2),
    ];
    let first = project_with_metadata(&[&lib, &helper, &before], &original, 1, None);
    let warm = project_with_metadata(&[&lib, &helper, &after], &original, 2, Some(&first));
    let cold = project_with_metadata(&[&lib, &helper, &after], &original, 2, None);
    assert!(std::ptr::eq(
        rust_preparation(&first),
        rust_preparation(&warm)
    ));
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_eq!(warm.graph().edges(), cold.graph().edges());
    assert_eq!(
        warm.static_uses().collect::<Vec<_>>(),
        cold.static_uses().collect::<Vec<_>>()
    );
    let reallocated_lib = IndexedFile::new_with_shared_syntax(
        lib.path().clone(),
        Arc::new(lib.source().to_owned()),
        lib.file_key().clone(),
        lib.executable(),
        Arc::clone(lib.syntax_facts()),
    );
    let reallocated = project_with_metadata(
        &[&reallocated_lib, &helper, &after],
        &original,
        3,
        Some(&warm),
    );
    assert!(rust_preparation(&warm).shares_preparation(rust_preparation(&reallocated)));
    let reallocated_cold =
        project_with_metadata(&[&reallocated_lib, &helper, &after], &original, 3, None);
    assert_eq!(
        reallocated.graph().records(),
        reallocated_cold.graph().records()
    );
    assert_eq!(
        reallocated.graph().edges(),
        reallocated_cold.graph().edges()
    );
    let reopened_lib = source_file_with_key("src/lib.rs", lib.source(), lib.file_key().clone());
    let reopened =
        project_with_metadata(&[&reopened_lib, &helper, &after], &original, 3, Some(&warm));
    assert!(rust_preparation(&warm).shares_preparation(rust_preparation(&reopened)));
    let reused = project_with_metadata(
        &[&reopened_lib, &helper, &after],
        &original,
        4,
        Some(&reopened),
    );
    assert!(std::ptr::eq(
        rust_preparation(&reopened),
        rust_preparation(&reused)
    ));
    let renamed = project_with_metadata(&[&lib, &helper, &after], &changed, 3, Some(&warm));
    let cold_renamed = project_with_metadata(&[&lib, &helper, &after], &changed, 3, None);
    assert!(!std::ptr::eq(
        rust_preparation(&warm),
        rust_preparation(&renamed)
    ));
    assert_eq!(renamed.graph().records(), cold_renamed.graph().records());
    assert_same_uses(&renamed, &cold_renamed);
}

fn shares_python_file(
    first: &WorkspaceSemantics,
    second: &WorkspaceSemantics,
    file: &IndexedFile,
) -> bool {
    let held = |view: &WorkspaceSemantics| {
        Arc::clone(view.python_module_cache.as_ref().expect("Python modules"))
    };
    held(first).shares_file(&held(second), file.path())
}

#[test]
fn an_edited_python_file_takes_the_addresses_of_the_names_it_keeps() {
    let before = "def first():\n    pass\n\n\nclass Kept:\n    def run(self):\n        pass\n";
    let first = static_project(&[&source_file("core.py", before)], 1, None);
    for (edit, taken) in [
        // A name at the end, one at the start that moves every other, one that goes.
        (format!("{before}\n\ndef last():\n    pass\n"), Some(3)),
        (format!("def zero():\n    pass\n\n\n{before}"), Some(3)),
        (before.replacen("first", "renamed", 1), Some(2)),
        (before.replacen("Kept", "Other", 1), Some(1)),
        // A name stated twice is one address, and a broken file has those of its valid part.
        (format!("{before}\n\ndef first():\n    return 2\n"), Some(3)),
        (format!("{before}\n\ndef broken(\n"), None),
    ] {
        let edited = source_file("core.py", &edit);
        let warm = static_project(&[&edited], 2, Some(&first));
        let cold = static_project(&[&edited], 2, None);
        let held = |view: &WorkspaceSemantics| {
            Arc::clone(view.python_module_cache.as_ref().expect("Python modules"))
        };
        let (first, warm, cold) = (held(&first), held(&warm), held(&cold));
        let (addresses, kept) = warm.addresses(&first, edited.path());
        assert_eq!(addresses, cold.addresses(&first, edited.path()).0, "{edit}");
        if let Some(taken) = taken {
            assert_eq!(kept, taken, "{edit}");
        }
    }
}

#[test]
fn a_python_edit_prepares_the_edited_file_alone() {
    let package = source_file("pkg/__init__.py", "from .core import Reader as Reader\n");
    let other = source_file("pkg/other.py", "def other():\n    return 1\n");
    let before = source_file("pkg/core.py", "class Reader:\n    pass\n");
    let first = static_project(&[&package, &before, &other], 1, None);
    // The class moves, then goes: the alias of the unchanged package file follows both.
    for (revision, text) in [
        (2, "class Writer:\n    pass\n\n\nclass Reader:\n    pass\n"),
        (3, "class Writer:\n    pass\n"),
    ] {
        let edited = source_file("pkg/core.py", text);
        let files = [&package, &edited, &other];
        let warm = static_project(&files, revision, Some(&first));
        let cold = static_project(&files, revision, None);
        assert!(shares_python_file(&first, &warm, &package));
        assert!(shares_python_file(&first, &warm, &other));
        assert!(!shares_python_file(&first, &warm, &edited));
        assert_eq!(warm.graph().records(), cold.graph().records());
        assert_eq!(warm.graph().edges(), cold.graph().edges());
        assert_same_uses(&warm, &cold);
    }
}

#[test]
fn a_python_project_file_prepares_the_modules_below_it() {
    let below = source_file("lib/src/pkg/core.py", "def core():\n    return 1\n");
    let beside = source_file("tool.py", "def tool():\n    return 1\n");
    let files = [&below, &beside];
    let manifest = ProjectPath::new("lib/pyproject.toml").expect("manifest path");
    let metadata = [PackageSource::new(&manifest, "[project]\nname = 'lib'\n")];
    let first = static_project(&files, 1, None);
    let warm = project_with_metadata(&files, &metadata, 2, Some(&first));
    let cold = project_with_metadata(&files, &metadata, 2, None);
    assert!(!shares_python_file(&first, &warm, &below));
    assert!(shares_python_file(&first, &warm, &beside));
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_eq!(warm.graph().edges(), cold.graph().edges());
    assert_same_uses(&warm, &cold);
}

#[test]
fn a_text_file_beside_the_manifest_keeps_the_rust_preparation() {
    let lib = source_file(
        "src/lib.rs",
        "mod helper; pub fn start() { helper::ready(); }",
    );
    let helper = source_file("src/helper.rs", "pub fn ready() {}");
    let files = [&lib, &helper];
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let page = ProjectPath::new("README.md").expect("page path");
    let metadata = |text: &'static str| {
        [
            PackageSource::new(&manifest, "[package]\nname = 'first'\nversion = '0.1.0'"),
            PackageSource::new(&page, text),
        ]
    };
    let first = project_with_metadata(&files, &metadata("# One"), 1, None);
    let warm = project_with_metadata(&files, &metadata("# Two"), 2, Some(&first));
    let cold = project_with_metadata(&files, &metadata("# Two"), 2, None);
    assert!(std::ptr::eq(
        rust_preparation(&first),
        rust_preparation(&warm)
    ));
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_eq!(warm.graph().edges(), cold.graph().edges());
    assert_same_uses(&warm, &cold);
}

#[test]
fn rust_preparation_comes_from_the_publication_the_input_names() {
    let fixture_file_key = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::rust_preparation_comes_from_the_publication_the_input_names"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [
        PackageSource::new(&manifest, "[package]\nname = 'first'\nversion = '0.1.0'")
            .with_identity(&fixture_file_key),
    ];
    let lib = source_file(
        "src/lib.rs",
        "mod helper; pub fn start() { helper::ready(); }",
    );
    let before = source_file("src/helper.rs", "pub fn ready() {}");
    let after = source_file("src/helper.rs", "pub fn ready() {}\npub fn added() {}\n");
    // The earlier build of the changed tree, and the publication it follows, built over
    // the tree before the change: its namespace is not the changed tree's.
    let base = project_with_metadata(&[&lib, &before], &metadata, 1, None);
    let earlier = project_with_metadata(&[&lib, &after], &metadata, 2, Some(&base));
    assert!(
        !std::ptr::eq(rust_preparation(&base), rust_preparation(&earlier)),
        "an added declaration is not a body edit"
    );

    let reread_lib = source_file_with_key("src/lib.rs", lib.source(), lib.file_key().clone());
    let reread = source_file_with_key(
        "src/helper.rs",
        after.source(),
        crate::test_capture::static_key("another identity of the same bytes"),
    );
    let files = [&reread_lib, &reread];
    let alone = project_prepared_by(&files, &metadata, 3, (Some(&base), None));
    assert!(
        !alone.rust_module_cache.as_ref().is_some_and(|held| {
            earlier
                .rust_module_cache
                .as_ref()
                .is_some_and(|earlier| held.shares_preparation(earlier))
        }),
        "the base's preparation does not answer for the changed tree"
    );
    let named = project_prepared_by(&files, &metadata, 3, (Some(&base), Some(&earlier)));
    assert!(
        rust_preparation(&earlier).shares_preparation(rust_preparation(&named)),
        "the preparation of the earlier build of the same tree is kept"
    );
    let cold = project_with_metadata(&files, &metadata, 3, None);
    assert_eq!(named.graph().records(), cold.graph().records());
    assert_same_uses(&named, &cold);
}

/// The build that lays the files of an overlay over its base takes the rows the build of
/// those files alone admitted, and holds what a build that made them again holds.
#[test]
fn a_build_over_the_base_takes_the_rows_of_the_files_built_alone() {
    let user = source_file(
        "user.ts",
        "import { first } from './target.js';\nexport function user() { first(); }",
    );
    let before = source_file("target.ts", "export function first() {}");
    let after = source_file(
        "target.ts",
        "export function added() {}\nexport class Holder { size = 1; }\nexport function first() { added(); }",
    );
    let base = static_project(&[&user, &before], 1, None);
    let alone = static_project(&[&after], 2, None);
    let files = [&user, &after];
    let apart = project_prepared_by(&files, &[], 3, (Some(&base), None));

    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .install()
        .expect("recorder");
    let shared = project_prepared_by(&files, &[], 3, (Some(&base), Some(&alone)));
    drop(recorder);
    let records = drain.queued_records();
    let admission = records
        .iter()
        .find(|record| record.message() == "Admitted captured declarations")
        .expect("the admission is recorded");
    let fields: serde_json::Value =
        serde_json::from_str(admission.fields()).expect("record fields");
    for (field, files) in [
        ("files", "2"),
        ("carried_files", "1"),
        ("prepared_files", "1"),
    ] {
        assert_eq!(fields[field], files, "{field}: {fields}");
    }

    let cold = static_project(&files, 3, None);
    for other in [&apart, &cold] {
        assert_eq!(shared.graph().records(), other.graph().records());
        assert_eq!(shared.graph().edges(), other.graph().edges());
        assert_same_uses(&shared, other);
    }
    // The next edit follows the build that took the rows as it follows any other.
    let next = source_file(
        "target.ts",
        "export function first() {}\nexport function last() {}",
    );
    let files = [&user, &next];
    let warm = static_project(&files, 4, Some(&shared));
    let cold = static_project(&files, 4, None);
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_eq!(warm.graph().edges(), cold.graph().edges());
    assert_same_uses(&warm, &cold);
}

#[test]
fn removed_units_drop_their_definitions_and_only_the_original_publication_can_carry_docs() {
    let stable = source_file("stable.ts", "export function waitHere() {}");
    let removed = source_file("removed.ts", "export function gone() {}");
    let first = static_project(&[&stable, &removed], 1, None);
    let fork = static_project(&[&stable, &removed], 1, None);
    let next = static_project(&[&stable], 2, Some(&first));
    let fresh = static_project(&[&stable], 2, None);
    assert!(next.carries_declaration_identities(stable.path()));
    assert!(!next.carries_declaration_identities(removed.path()));
    assert!(first.definitions.as_ref().shares_spans(
        next.definitions.as_ref(),
        &rift_core::SourceUnitId::for_project(stable.path()).expect("physical unit")
    ));
    assert_eq!(next.graph().records(), fresh.graph().records());
    assert_same_uses(&next, &fresh);

    let language = Language::from_identity_segment("javascript").expect("language");
    let sources =
        [PackageSource::new(stable.path(), stable.source()).with_identity(stable.file_key())];
    let input = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        &sources,
        &[],
        &[],
        ExactPackageLimits::new(16, 32_768),
    )
    .expect("namespace");
    let other = WorkspaceSemantics::prepare_captured_project_facts_after(
        input,
        &[&stable],
        2,
        Some(&first),
    )
    .expect("prepared from original")
    .build(Some(fork.graph()))
    .expect("normalized from fork")
    .semantics;
    assert!(!other.carries_declaration_identities(stable.path()));
    assert_eq!(other.graph().records(), fresh.graph().records());
}

#[test]
fn unchanged_document_anchors_are_shared_only_under_the_captured_owner() {
    let document = source_file("settings.json", r#"{"enabled":true}"#);
    let first_source = source_file("index.ts", "export function initial() {}");
    let edited_source = source_file("index.ts", "export function updated() {}");
    let previous = static_project(&[&document, &first_source], 1, None);
    let next = static_project(&[&document, &edited_source], 2, Some(&previous));
    let fresh = static_project(&[&document, &edited_source], 2, None);
    let anchors = |semantics: &WorkspaceSemantics| {
        Arc::clone(
            semantics.captured_sources.files[document.path()]
                .placement
                .shared_identity_anchors()
                .expect("JSON declarations have identities"),
        )
    };
    assert!(Arc::ptr_eq(&anchors(&previous), &anchors(&next)));
    assert_eq!(anchors(&next), anchors(&fresh));
    assert_eq!(next.graph().records(), fresh.graph().records());
    let selected = super::SelectedFile {
        path: document.path(),
        source: document.source(),
        syntax: document.syntax(),
        identity: document.file_key().clone(),
    };
    let other = SymbolNamespace::NamedLocal {
        name: "other".into(),
    };
    assert!(
        previous
            .captured_sources
            .document_anchors(
                &other,
                &selected,
                previous.captured_sources.syntax.expect("limits")
            )
            .is_none()
    );
}

#[test]
fn malformed_documents_reuse_only_the_same_validated_facts() {
    let document = source_file("style.css", ".panel { color: red; }\n.broken {");
    assert!(document.syntax().has_errors());
    let old = source_file("index.ts", "function before() {}");
    let new = source_file("index.ts", "function after() {}");
    let previous = static_project(&[&document, &old], 1, None);
    let next = static_project(&[&document, &new], 2, Some(&previous));
    let held = &previous.captured_sources;
    let limits = held.syntax.expect("captured syntax limits");
    let selected = super::SelectedFile {
        path: document.path(),
        source: document.source(),
        syntax: document.syntax(),
        identity: document.file_key().clone(),
    };
    let placement = held
        .document_anchors(&SymbolNamespace::Local, &selected, limits)
        .expect("same validation");
    let anchors = placement
        .shared_identity_anchors()
        .expect("valid declarations");
    assert_eq!(
        anchors[".panel"].as_str(),
        "rift://symbol/css/style.css#.panel"
    );
    assert!(Arc::ptr_eq(
        anchors,
        next.captured_sources.files[document.path()]
            .placement
            .shared_identity_anchors()
            .expect("reused")
    ));
    let changed = SyntaxLimits::new(1, 1, 1).expect("positive limits");
    assert!(
        held.document_anchors(&SymbolNamespace::Local, &selected, changed)
            .is_none()
    );
    let reparsed = source_file("style.css", document.source());
    let different = super::SelectedFile {
        syntax: reparsed.syntax(),
        ..selected
    };
    assert!(
        held.document_anchors(&SymbolNamespace::Local, &different, limits)
            .is_none()
    );
}

#[test]
fn cancellation_interrupts_a_single_file_during_declaration_placement() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for (path, text) in [
        ("style.css", ".a {} .b {} .c {} .d {} .e {}"),
        ("client.c", "int a; int b; int c; int d; int e;"),
    ] {
        let file = source_file(path, text);
        let files = [PackageSource::new(file.path(), file.source()).with_identity(file.file_key())];
        let input = ModulePlacementInput::project(
            &SymbolNamespace::Local,
            file.syntax().language(),
            &files,
            &[],
            &[],
            ExactPackageLimits::new(16, 32_768),
        )
        .expect("namespace");
        let checks = AtomicUsize::new(0);
        let cancelled = WorkspaceSemantics::prepare_captured_project_facts_cancellable(
            input,
            &[&file],
            1,
            None,
            &|| checks.fetch_add(1, Ordering::Relaxed) >= 4,
        );
        let Err(error) = cancelled else {
            panic!("completed a cancelled file")
        };
        assert_eq!(
            error.slug(),
            rift_error::errors::index::workspace_cancelled::SLUG
        );
        WorkspaceSemantics::prepare_captured_project_facts_cancellable(
            input,
            &[&file],
            1,
            None,
            &|| false,
        )
        .expect("uninterrupted preparation");
    }
}

#[test]
fn shared_component_syntax_keeps_one_module_per_indexed_path() {
    for extension in ["vue", "svelte"] {
        let first = source_file(
            &format!("ui/Panel.{extension}"),
            "<script>function label() {}</script>",
        );
        let other = IndexedFile::new_with_shared_syntax(
            ProjectPath::new(format!("ui/Other.{extension}")).expect("path"),
            Arc::new(first.source().to_owned()),
            first.file_key().clone(),
            false,
            Arc::clone(first.syntax_facts()),
        );
        for file in [&first, &other] {
            let symbols = file.syntax().symbols();
            assert_eq!(symbols.len(), 2);
            assert_eq!(symbols[0].name, file.path().as_str());
            assert_eq!(symbols[0].qualified_name, file.path().as_str());
            assert!(
                symbols[0]
                    .kinds
                    .contains(&rift_protocol::read::SymbolKind::Module)
            );
            assert_eq!(symbols[1].name, "label");
        }
    }
}

#[test]
fn unchanged_admitted_files_share_placements_and_facts_across_held_revisions() {
    use get_size2::{GetSize, StandardTracker};
    let stable = source_file("stable.mjs", "export function stable() {}");
    let old = source_file("changed.mjs", "export function initial() {}");
    let changed = source_file("changed.mjs", "/* moved */ export function fresh() {}");
    let first = static_project(&[&stable, &old], 1, None);
    let second = static_project(&[&stable, &changed], 2, Some(&first));
    let third = static_project(&[&stable, &old], 3, Some(&second));
    let cold = static_project(&[&stable, &old], 3, None);
    let first_stable = &first.captured_sources.files[stable.path()];
    for view in [&second, &third] {
        let current = &view.captured_sources.files[stable.path()];
        assert!(Arc::ptr_eq(&first_stable.placement, &current.placement));
        assert!(first_stable.facts.ptr_eq(&current.facts));
        assert!(
            first
                .definitions
                .as_ref()
                .shares_spans(view.definitions.as_ref(), current.placement.unit(),)
        );
        let row = |view: &WorkspaceSemantics| {
            let key = &view.graph().records()[0].contributions()[0];
            view.graph()
                .contribution(key)
                .expect("provider row")
                .facts()
                .expect("facts")
                .name()
                .as_ptr()
        };
        assert_eq!(row(&first), row(view));
    }
    assert!(!Arc::ptr_eq(
        &first.captured_sources.files[old.path()].placement,
        &second.captured_sources.files[changed.path()].placement,
    ));
    assert_eq!(third.graph().records(), cold.graph().records());
    assert_eq!(third.graph().references(), cold.graph().references());
    assert_eq!(third.graph().edges(), cold.graph().edges());
    assert_same_uses(&third, &cold);
    let (first_bytes, tracker) = first.get_heap_size_with_tracker(StandardTracker::new());
    let (second_bytes, tracker) = second.get_heap_size_with_tracker(tracker);
    let (third_bytes, _) = third.get_heap_size_with_tracker(tracker);
    eprintln!(
        "held semantic material bytes by generation: {first_bytes}, {second_bytes}, {third_bytes}"
    );
    assert!(first_bytes > 0 && second_bytes > 0 && third_bytes > 0);
    assert!(third_bytes < cold.get_heap_size_with_tracker(StandardTracker::new()).0);
    let weak = Arc::downgrade(stable.syntax_facts());
    drop(stable);
    assert!(weak.upgrade().is_none());
}

#[test]
fn unsupported_rust_use_keeps_independent_static_calls() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::unsupported_rust_use_keeps_independent_static_calls"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let rust = source_file(
        "src/lib.rs",
        "pub use ::dependency::Thing as Foreign; fn leaf() {} pub fn run() { leaf(); }",
    );
    let typescript = source_file(
        "main.ts",
        "function leaf() {} export function run() { leaf(); }",
    );
    let files = [&rust, &typescript];
    let sources = files
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()));
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [captured_source(
        &manifest,
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2024'\n",
    )
    .with_identity(&fixture_file_key_1)];
    let language = Language::from_identity_segment("typescript").expect("TypeScript language");
    let input = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        &sources,
        &metadata,
        &[],
        ExactPackageLimits::new(16, 32_768),
    )
    .expect("captured context");
    let view = WorkspaceSemantics::build_captured_project_facts(input, &files, 7, None)
        .expect("captured static semantics")
        .semantics;

    let calls = view
        .static_occurrences()
        .filter(|occurrence| occurrence.role == rift_core::ReferenceRole::Call)
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2, "{calls:?}");
    for file in files {
        let call = calls
            .iter()
            .find(|call| call.binding.unit().key().as_str() == file.path().as_str())
            .expect("the file contributes its static call");
        let target = call.target_binding.as_ref().expect("local callee");
        assert_eq!(call.binding.unit(), target.unit());
        assert!(view.static_call_evidence_complete(
            call.binding.unit(),
            Some(rift_syntax::ByteRange {
                start: call.binding.range().start(),
                end: call.binding.range().end(),
            }),
        ));
    }
    assert_eq!(
        view.static_targets_omitted()
            .get(&rift_protocol::read::EdgeKind::Imports),
        Some(&1)
    );
}

#[test]
fn external_targets_keep_their_physical_usages_and_omissions_by_unit() {
    let text = "import { readFileSync } from 'node:fs'; import { lost } from 'undeclared'; export function load() { readFileSync('a'); }";
    let load = source_file("load.mjs", text);
    let other = source_file("other.mjs", "export function other() {}");
    let view = static_project(&[&load, &other], 7, None);
    let target =
        rift_protocol::identity::SymbolAddress::parse("rift://symbol/javascript/fs#readFileSync")
            .expect("runtime identity");
    let usages = view
        .static_usages(&target)
        .map(|(binding, range, _, role)| {
            let start = usize::try_from(range.start).expect("start");
            let end = usize::try_from(range.end).expect("end");
            assert_eq!(binding.unit().key().as_str(), "load.mjs");
            (&text[start..end], role)
        })
        .collect::<Vec<_>>();
    for role in [
        rift_core::ReferenceRole::Import,
        rift_core::ReferenceRole::Call,
        rift_core::ReferenceRole::Read,
    ] {
        assert!(usages.contains(&("readFileSync", role)), "{usages:?}");
    }
    assert_eq!(usages.len(), 3, "{usages:?}");
    let absent = rift_protocol::identity::SymbolAddress::parse("rift://symbol/javascript/fs")
        .expect("runtime identity");
    assert_eq!(view.static_usages(&absent).count(), 0);

    let omitted = |path: &str| {
        let unit = rift_core::SourceUnitId::new(
            rift_core::SourceResolverId::new("project").expect("project resolver"),
            rift_core::SourcePath::new(path).expect("source path"),
        )
        .expect("project unit");
        view.static_targets_omitted_in(&unit).cloned()
    };
    assert_eq!(
        omitted("load.mjs"),
        Some(
            [(rift_protocol::read::EdgeKind::Imports, 1)]
                .into_iter()
                .collect()
        )
    );
    assert_eq!(
        omitted("other.mjs"),
        Some(std::collections::BTreeMap::new())
    );
}

#[test]
fn static_call_targets_follow_edits_and_held_views_keep_original_occurrences() {
    let original = source_file(
        "main.mjs",
        "import { start as run } from './jobs.mjs'; export function caller() { run(); }",
    );
    let old_target = source_file("jobs.mjs", "export function start() {}");
    let original_view = static_project(&[&original, &old_target], 7, None);
    let moved_target = source_file("tasks.mjs", "export function start() {}");
    let edited = source_file(
        "main.mjs",
        "import { start as run } from './tasks.mjs'; export function caller() { run(); }",
    );
    let edited_view = static_project(&[&edited, &moved_target], 8, Some(&original_view));
    let cold_view = static_project(&[&edited, &moved_target], 8, None);
    for (view, expected) in [
        (
            &original_view,
            "rift://source?namespace=local&path=jobs.mjs",
        ),
        (&edited_view, "rift://source?namespace=local&path=tasks.mjs"),
        (&cold_view, "rift://source?namespace=local&path=tasks.mjs"),
    ] {
        let call = view
            .static_occurrences()
            .find(|occurrence| occurrence.role == rift_core::ReferenceRole::Call)
            .expect("captured call");
        assert_eq!(
            call.target_binding
                .as_ref()
                .expect("target declaration")
                .unit()
                .to_string(),
            expected
        );
    }
    let deleted_view = static_project(&[&edited], 9, Some(&edited_view));
    assert!(
        !deleted_view
            .static_occurrences()
            .any(|occurrence| occurrence.role == rift_core::ReferenceRole::Call)
    );
    for view in [&original_view, &edited_view] {
        assert_eq!(
            view.static_occurrences()
                .filter(|occurrence| occurrence.role == rift_core::ReferenceRole::Call)
                .count(),
            1
        );
        assert_eq!(
            view.static_occurrences()
                .filter(|occurrence| occurrence.role == rift_core::ReferenceRole::Import)
                .count(),
            1
        );
    }
}

#[test]
fn normal_captured_edit_shares_unchanged_primary_rows_and_keeps_usages_current() {
    let caller = source_file(
        "main.mjs",
        "import { start as run } from './jobs.mjs'; export function caller() { run(); }",
    );
    let target = source_file("jobs.mjs", "export function start() {}");
    let original = source_file("unrelated.mjs", "export const count = 1;");
    let edited = source_file("unrelated.mjs", "export const count = 2;");
    let first = static_project(&[&caller, &target, &original], 7, None);
    let after = static_project(&[&caller, &target, &edited], 8, Some(&first));
    let cold = static_project(&[&caller, &target, &edited], 8, None);
    let previous = first
        .static_resolution
        .replay
        .as_ref()
        .expect("captured replay");
    assert!(previous.compacted_positive_reads_for("main.mjs") > 0);
    let row = first
        .static_replay_artifact(caller.path())
        .expect("portable row");
    let files = [&caller, &target, &edited];
    let sources = files
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()));
    let language = Language::from_identity_segment("javascript").expect("language");
    let namespace = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        &sources,
        &[],
        &[],
        ExactPackageLimits::new(16, 32_768),
    )
    .expect("restart namespace");
    let restarted =
        WorkspaceSemantics::prepare_captured_project_facts_after(namespace, &files, 8, None)
            .expect("restart preparation")
            .build_with_replay(None, &|path, context| {
                (path == caller.path() && row.context.as_ref() == context.as_ref())
                    .then(|| Arc::clone(&row.bytes))
            })
            .expect("portable restart")
            .semantics;
    let restored = restarted
        .static_resolution
        .replay
        .as_ref()
        .expect("restored replay");
    assert_eq!(restored.restored, 1);
    assert!(restored.compacted_positive_reads_for("main.mjs") > 0);
    assert_same_uses(&restarted, &cold);

    let renamed = source_file("jobs.mjs", "export function moved() {}");
    let changed = static_project(&[&caller, &renamed, &edited], 9, Some(&after));
    assert!(
        previous
            .encode_path(caller.path(), Some(changed.graph()))
            .is_none()
    );
    assert!(
        !changed
            .static_occurrences()
            .any(|row| row.role == rift_core::ReferenceRole::Call)
    );
    assert!(
        after
            .static_resolution
            .occurrences
            .shares_primary_at(&first.static_resolution.occurrences, "main.mjs")
    );
    assert!(
        !after
            .static_resolution
            .occurrences
            .shares_primary_at(&cold.static_resolution.occurrences, "main.mjs")
    );
    assert_same_uses(&after, &cold);
    assert!(
        after
            .static_resolution
            .occurrences
            .iter()
            .any(|row| { !row.is_usage() && row.binding.unit().key().as_str() == "main.mjs" })
    );
    assert!(
        after
            .static_occurrences()
            .all(crate::static_resolution::StaticOccurrence::is_usage)
    );

    let call = cold
        .static_occurrences()
        .find(|row| row.role == rift_core::ReferenceRole::Call)
        .expect("current call");
    let rift_provider::NormalizedTarget::Symbol(target) = &call.target else {
        panic!("normalized callable");
    };
    assert_eq!(
        after.static_usages(target).collect::<Vec<_>>(),
        cold.static_usages(target).collect::<Vec<_>>(),
    );
}

/// The pass over a bundle names thousands of its own declarations. It is kept like any other
/// while nothing it read changes, and runs again when a declaration it names comes, goes or
/// gets another name.
#[test]
fn a_pass_over_a_large_file_is_kept_until_something_it_read_changes() {
    use std::fmt::Write as _;

    const PARTS: usize = 4_200;
    let bundle = |called: usize| {
        let mut text = String::from("import { leaf } from './leaf.mjs';\n");
        for part in 0..PARTS {
            writeln!(text, "function part{part}() {{}}").expect("a declaration");
        }
        text.push_str("export function run() {\nleaf();\n");
        for part in 0..called {
            writeln!(text, "part{part}();").expect("a call");
        }
        text.push_str("}\n");
        local_file("bundle.mjs", &text)
    };
    let (large, shorter) = (bundle(PARTS), bundle(PARTS - 1));
    let leaf = local_file("leaf.mjs", "export function leaf() {}\n");
    let moved = local_file("leaf.mjs", "\n\nexport function leaf() {}\n");
    let renamed = local_file("leaf.mjs", "export function other() {}\n");
    let others = [1, 2, 3].map(|count| {
        let text = format!("export const count = {count};\n");
        local_file("unrelated.mjs", &text)
    });
    let calls = |view: &WorkspaceSemantics| {
        view.static_occurrences()
            .filter(|row| row.role == rift_core::ReferenceRole::Call)
            .count()
    };

    let mut revision = 1;
    let mut previous = static_project(&[&large, &leaf, &others[0]], revision, None);
    assert_eq!(calls(&previous), PARTS + 1);
    // The files, how many calls resolve, and whether the pass over the bundle is kept.
    let steps: [(&[&IndexedFile], usize, bool); 8] = [
        (&[&large, &leaf, &others[1]], PARTS + 1, true),
        (&[&large, &moved, &others[1]], PARTS + 1, false),
        (&[&large, &others[1]], PARTS, false),
        (&[&large, &others[2]], PARTS, true),
        (&[&large, &leaf, &others[2]], PARTS + 1, false),
        (&[&large, &renamed, &others[2]], PARTS, false),
        (&[&shorter, &renamed, &others[2]], PARTS - 1, false),
        (&[&shorter, &renamed, &others[0]], PARTS - 1, true),
    ];
    for (step, (files, resolved, is_kept)) in steps.into_iter().enumerate() {
        revision += 1;
        let next = static_project(files, revision, Some(&previous));
        assert_eq!(calls(&next), resolved, "step {step}");
        let rows = &next.static_resolution.occurrences;
        let before = &previous.static_resolution.occurrences;
        let is_shared = rows.shares_primary_at(before, "bundle.mjs");
        assert_eq!(is_shared, is_kept, "step {step}");
        assert_same_uses(&next, &static_project(files, revision, None));
        previous = next;
    }
}

#[test]
fn a_restored_ecmascript_pass_replays_after_a_rust_declaration_edit() {
    let caller = source_file(
        "main.mjs",
        "import { start as run } from './jobs.mjs'; export function caller() { run(); }",
    );
    let target = source_file("jobs.mjs", "export function start() {}");
    let library = source_file("src/lib.rs", "pub fn first() {}\n");
    let extended = source_file("src/lib.rs", "pub fn first() {}\npub fn second() {}\n");
    let files = [&caller, &target, &library];
    let row = static_project(&files, 1, None)
        .static_replay_artifact(caller.path())
        .expect("portable row");
    let sources = files
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()));
    let language = Language::from_identity_segment("javascript").expect("language");
    let namespace = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        &sources,
        &[],
        &[],
        ExactPackageLimits::new(16, 32_768),
    )
    .expect("restart namespace");
    let restarted =
        WorkspaceSemantics::prepare_captured_project_facts_after(namespace, &files, 2, None)
            .expect("restart preparation")
            .build_with_replay(None, &|path, context| {
                (path == caller.path() && row.context.as_ref() == context.as_ref())
                    .then(|| Arc::clone(&row.bytes))
            })
            .expect("portable restart")
            .semantics;
    let replay = restarted.static_resolution.replay.as_deref();
    assert_eq!(replay.expect("restored replay").restored, 1);

    let edited = [&caller, &target, &extended];
    let warm = static_project(&edited, 3, Some(&restarted));
    let replay = warm.static_resolution.replay.as_deref();
    assert_eq!(replay.expect("current replay").reused, 2);
    assert_same_uses(&warm, &static_project(&edited, 3, None));
}

#[test]
fn changed_captured_metadata_changes_identity_without_changing_source_or_history() {
    let file = source();
    let sources = [PackageSource::new(file.path(), file.source()).with_identity(file.file_key())];
    let metadata_path = ProjectPath::new("Cargo.toml").expect("metadata path");
    let language = Language::from_identity_segment("rust").expect("Rust language");
    let owner = SymbolNamespace::Local;
    let mut captured = None;
    let mut old_identity = None;
    for (revision, name) in [(7, "beacon"), (8, "compass")] {
        let metadata = format!("[package]\nname='{name}'\nversion='1.0.0'\n");
        let fixture_file_key_1 = crate::test_capture::captured_key(&metadata);
        let context =
            [PackageSource::new(&metadata_path, &metadata).with_identity(&fixture_file_key_1)];
        let input = ModulePlacementInput::project(
            &owner,
            &language,
            &sources,
            &context,
            &[],
            ExactPackageLimits::new(2, 256),
        )
        .expect("captured context");
        let prepared = WorkspaceSemantics::prepare_captured_project_facts_after(
            input,
            &[&file],
            revision,
            captured.as_ref(),
        )
        .expect("admission with current metadata");
        assert!(prepared.admitted[0].held.is_none());
        let built = prepared
            .build(captured.as_ref().map(WorkspaceSemantics::graph))
            .expect("captured semantics");
        let assembled = built
            .semantics
            .assembled("rift://declaration/rust/src/lib.rs/start")
            .expect("retained declaration");
        let expected = crate::PackageAnalyzer::symbol_address(
            &(owner.clone()),
            &language,
            &rift_protocol::identity::SymbolPath::declaration(
                vec![name.to_owned()],
                vec!["start".to_owned()],
            ),
        )
        .expect("logical namespace")
        .as_str()
        .to_owned();
        assert_eq!(
            assembled.identity().expect("current proof").as_str(),
            expected
        );
        assert_eq!(assembled.facts().expect("retained facts").name(), "start");
        if let Some(previous) = &captured {
            let held = previous
                .assembled("rift://declaration/rust/src/lib.rs/start")
                .expect("historical declaration");
            assert_eq!(
                held.identity().expect("historical proof").as_str(),
                old_identity.as_deref().expect("old identity")
            );
        }
        old_identity = Some(expected);
        captured = Some(built.semantics);
    }
    assert_eq!(file.source(), "pub fn start() {}");
}

#[test]
fn named_owner_preserves_project_unit_and_missing_metadata_does_not_reuse_history() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::named_owner_preserves_project_unit_and_missing_metadata_does_not_reuse_history"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let file = source();
    let sources = [PackageSource::new(file.path(), file.source()).with_identity(file.file_key())];
    let metadata_path = ProjectPath::new("Cargo.toml").expect("metadata path");
    let context = [captured_source(
        &metadata_path,
        "[package]\nname='beacon'\nversion='1.0.0'\n",
    )
    .with_identity(&fixture_file_key_1)];
    let language = Language::from_identity_segment("rust").expect("Rust language");
    for owner in [
        SymbolNamespace::Local,
        SymbolNamespace::NamedLocal {
            name: "api".to_owned(),
        },
    ] {
        let input = ModulePlacementInput::project(
            &owner,
            &language,
            &sources,
            &context,
            &[],
            ExactPackageLimits::new(2, 256),
        )
        .expect("captured context");
        let built = WorkspaceSemantics::build_captured_project_facts(input, &[&file], 7, None)
            .expect("current namespace");
        let assembled = built
            .semantics
            .assembled("rift://declaration/rust/src/lib.rs/start")
            .expect("declaration");

        SymbolAddress::parse(assembled.identity().expect("canonical identity").as_str())
            .expect("shared codec");
        for key in assembled.contributions() {
            let contribution = built
                .semantics
                .graph()
                .contribution(key)
                .expect("captured contribution");
            assert_eq!(
                contribution
                    .source()
                    .expect("physical source")
                    .unit()
                    .to_string(),
                "rift://source?namespace=local&path=src/lib.rs"
            );
        }
        let input = ModulePlacementInput::project(
            &owner,
            &language,
            &sources,
            &[],
            &[],
            ExactPackageLimits::new(1, 256),
        )
        .expect("source without metadata");
        let unknown = WorkspaceSemantics::build_captured_project_facts(
            input,
            &[&file],
            8,
            Some(built.semantics.graph()),
        )
        .expect("unresolved current declaration");
        let unknown = unknown
            .semantics
            .assembled("rift://declaration/rust/src/lib.rs/start")
            .expect("retained facts");
        assert!(unknown.identity().is_none());
        assert_eq!(unknown.facts().expect("physical facts").name(), "start");
        assert!(
            built
                .semantics
                .assembled("rift://declaration/rust/src/lib.rs/start")
                .expect("immutable previous declaration")
                .identity()
                .is_some()
        );
    }
}

#[test]
fn captured_source_membership_mismatch_and_duplicate_documents_refuse() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::captured_source_membership_mismatch_and_duplicate_documents_refuse"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let file = source();
    let owner = SymbolNamespace::Local;
    let language = Language::from_identity_segment("rust").expect("Rust language");
    let changed = [
        PackageSource::new(file.path(), "pub fn changed() {}").with_identity(&fixture_file_key_1)
    ];
    let input = ModulePlacementInput::project(
        &owner,
        &language,
        &changed,
        &[],
        &[],
        ExactPackageLimits::new(1, 256),
    )
    .expect("different captured bytes");
    assert!(WorkspaceSemantics::build_captured_project_facts(input, &[&file], 7, None).is_err());
    let sources = [captured_source(file.path(), file.source())];
    let input = ModulePlacementInput::project(
        &owner,
        &language,
        &sources,
        &[],
        &[],
        ExactPackageLimits::new(1, 256),
    )
    .expect("captured source");
    assert!(
        WorkspaceSemantics::build_captured_project_facts(input, &[&file, &file], 7, None).is_err()
    );
}

#[test]
fn typescript_reexports_retain_alias_declarations_and_edges() {
    let barrel = source_file(
        "index.ts",
        "export * from './jobs.js'; export { default as run } from './job.js';",
    );
    let jobs = source_file("jobs.ts", "export function leaf() {}");
    let job = source_file("job.ts", "export default function () { return 1; }");
    let view = static_project(&[&barrel, &jobs, &job], 1, None);
    let aliases = graph_aliases(&view).collect::<Vec<_>>();
    assert_eq!(aliases.len(), 2);
    assert!(
        aliases
            .iter()
            .any(|edge| edge.0.as_str().ends_with("index#leaf")
                && edge.1.as_str().ends_with("jobs#leaf"))
    );
    assert!(
        aliases
            .iter()
            .any(|edge| edge.0.as_str().ends_with("index#run")
                && edge.1.as_str().ends_with("job#default"))
    );
    for alias in aliases {
        assert!(
            view.graph()
                .records()
                .iter()
                .any(|record| record.identity() == Some(alias.0))
        );
    }
}

#[test]
fn captured_project_reexports_recheck_missing_targets_and_ambiguous_stars() {
    fn aliases(view: &WorkspaceSemantics) -> Vec<(String, String)> {
        graph_aliases(view)
            .map(|edge| (edge.0.as_str().to_owned(), edge.1.as_str().to_owned()))
            .collect()
    }
    let barrel = source_file(
        "index.ts",
        "export * from './first.js'; export * from './second.js';",
    );
    let first = source_file("first.ts", "export function kept() {}");
    let missing = static_project(&[&barrel, &first], 1, None);
    let second = source_file(
        "second.ts",
        "export function kept() {} export function added() {}",
    );
    let files = [&second, &barrel, &first];
    let warm = static_project(&files, 2, Some(&missing));
    let fresh = static_project(&files, 2, None);
    assert_eq!(aliases(&warm), aliases(&fresh));
    let edges = aliases(&warm);
    assert!(
        edges
            .iter()
            .any(|(from, to)| from.ends_with("/index#added") && to.ends_with("/second#added"))
    );
    assert!(!edges.iter().any(|(from, _)| from.ends_with("/index#kept")));
    let changed = source_file("second.ts", "export function other() {}");
    let files = [&barrel, &first, &changed];
    let warm = static_project(&files, 3, Some(&warm));
    assert_eq!(aliases(&warm), aliases(&static_project(&files, 3, None)));
    assert!(
        aliases(&warm)
            .iter()
            .any(|(from, to)| from.ends_with("/index#kept") && to.ends_with("/first#kept"))
    );
}

/// Every observable static output of one publication, without the retained replay inputs.
fn rust_preparation(view: &WorkspaceSemantics) -> &crate::analyzer::module::RustModuleCache {
    view.rust_module_cache
        .as_deref()
        .expect("captured Rust namespace")
}

fn assert_same_preparation(
    warm: &crate::analyzer::module::PreparedModule,
    cold: &crate::analyzer::module::PreparedModule,
) {
    assert_eq!(warm.anchors, cold.anchors);
    assert_eq!(warm.rust_modules, cold.rust_modules);
    assert_eq!(warm.outside_modules, cold.outside_modules);
    assert_eq!(warm.rust_crates, cold.rust_crates);
    assert_eq!(warm.alias_visibilities, cold.alias_visibilities);
    assert_eq!(warm.exports, cold.exports);
    assert_eq!(warm.unresolved_exports, cold.unresolved_exports);
}

#[test]
fn a_body_edit_keeps_the_rust_preparation_and_equals_cold() {
    const LIBRARY: &str = "pub fn first() -> u8 {\n    1\n}\n\npub fn second() -> u8 {\n    2\n}\n\n\
                           pub struct Third;\n\npub use crate::second as again;\n";
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::a_body_edit_keeps_the_rust_preparation_and_equals_cold"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_2 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::a_body_edit_keeps_the_rust_preparation_and_equals_cold"
        )
        .to_owned(),
        "2".to_owned(),
        "source".to_owned(),
    );
    let fixture_file_key_3 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::a_body_edit_keeps_the_rust_preparation_and_equals_cold"
        )
        .to_owned(),
        "3".to_owned(),
        "source".to_owned(),
    );

    let paths = ["Cargo.toml", "a/Cargo.toml", "b/Cargo.toml"]
        .map(|path| ProjectPath::new(path).expect("manifest path"));
    let manifests = [
        PackageSource::new(&paths[0], "[workspace]\nmembers = [\"a\", \"b\"]\n")
            .with_identity(&fixture_file_key_1),
        PackageSource::new(
            &paths[1],
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .with_identity(&fixture_file_key_2),
        PackageSource::new(
            &paths[2],
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [dependencies]\na = { path = \"../a\" }\n",
        )
        .with_identity(&fixture_file_key_3),
    ];
    let library = source_file("a/src/lib.rs", LIBRARY);
    let caller = source_file(
        "b/src/lib.rs",
        "pub use a::{again, second, Third};\npub fn run() -> u8 { a::first() + second() + again() }\n",
    );
    // The previous publication stays held, as the server holds it while it builds the next.
    let first = project_with_metadata(&[&library, &caller], &manifests, 1, None);
    let held = rust_preparation(&first);
    assert!(
        held.prepared()
            .exports
            .iter()
            .any(|row| row.path == "a/src/lib.rs"),
        "{:?}",
        held.prepared().exports
    );
    let outcome = |inserted: &str| {
        let edited = source_file(
            "a/src/lib.rs",
            &LIBRARY.replacen("    1\n", &format!("    {inserted}\n    1\n"), 1),
        );
        let warm = project_with_metadata(&[&edited, &caller], &manifests, 2, Some(&first));
        let cold = project_with_metadata(&[&edited, &caller], &manifests, 2, None);
        let (kept, rebuilt) = (rust_preparation(&warm), rust_preparation(&cold));
        assert_same_preparation(kept.prepared(), rebuilt.prepared());
        // The export of `a/src/lib.rs` lies below the edit, so its position moved.
        assert_ne!(kept.prepared().exports, held.prepared().exports);
        assert_eq!(warm.graph().records(), cold.graph().records());
        assert_eq!(warm.graph().edges(), cold.graph().edges());
        if kept.shares_anchors(held) {
            "reused"
        } else {
            "source"
        }
    };
    assert_eq!(outcome("second();"), "reused");
    // A `let` adds a local binding declaration and a `StaticBinding` row inside the body,
    // which the namespace pass ignores.
    assert_eq!(outcome("let x = 1;"), "reused");
    // The first macro call inside a function body turns the library walk of the file
    // open: `module_traversal_is_closed` admits crate-level invocations only.
    assert_eq!(outcome("println!(\"x\");"), "source");
    assert_eq!(outcome("impl Third {}"), "source");
}

/// Whether `src/lib.rs` keeps the Rust preparation when the statement `before` in one of its
/// functions becomes `after`. Another function has a macro call of its own, and a macro call
/// below both declares a module. The publication equals a cold build either way.
fn keeps_the_preparation(before: &str, after: &str) -> bool {
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let manifest = [PackageSource::new(&manifest, MODULE_MANIFESTS[0])];
    let library = |statement: &str| {
        let text = format!(
            "#[macro_use]\nmod macros;\npub mod caller;\n\
             pub fn work(x: bool) -> u8 {{\n    let y = 1;\n    {statement}\n    y\n}}\n\
             pub fn other() {{ println!(\"other\"); }}\n\
             cfg_rt! {{ pub mod runtime; }}\npub struct Last;\n"
        );
        source_file("src/lib.rs", &text)
    };
    let (old, new) = (library(before), library(after));
    let macros = source_file(
        "src/macros.rs",
        "macro_rules! cfg_rt { ($($item:item)*) => { $( #[cfg(feature = \"extra\")] $item )* } }\n",
    );
    let runtime = source_file("src/runtime.rs", "pub fn start() -> u8 { 1 }\n");
    let caller = source_file(
        "src/caller.rs",
        "use crate::Last;\npub fn run(_: Last) -> u8 { crate::runtime::start() + crate::work(true) }\n",
    );
    let build = |library, revision, previous: Option<&WorkspaceSemantics>| {
        let files = [&caller, library, &macros, &runtime];
        project_with_metadata(&files, &manifest, revision, previous)
    };
    let first = build(&old, 1, None);
    let warm = build(&new, 2, Some(&first));
    let cold = build(&new, 2, None);
    let (kept, rebuilt) = (rust_preparation(&warm), rust_preparation(&cold));
    assert_same_preparation(kept.prepared(), rebuilt.prepared());
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_eq!(warm.graph().edges(), cold.graph().edges());
    assert_eq!(static_outputs(&warm), static_outputs(&cold));
    assert_same_uses(&warm, &cold);
    kept.shares_anchors(rust_preparation(&first))
}

/// A cold build read these bodies for effects on the macros below them and lost the module,
/// while the edit of a body kept it.
#[test]
fn a_body_edit_above_a_macro_call_with_a_module_equals_a_cold_build() {
    for (one, other) in [
        ("if x { other(); }", "if !(x) { other(); }"),
        ("panic!(\"x\");", "println!(\"x\");"),
    ] {
        for (before, after) in [(one, other), (other, one)] {
            let kept = keeps_the_preparation(before, after);
            assert!(kept, "{before} to {after}");
        }
    }
}

#[test]
fn a_macro_call_added_removed_or_wrapped_in_a_body_keeps_the_preparation() {
    for (one, other) in [
        ("", "println!(\"x\");"),
        ("drop(y);", "drop(vec![y]);"),
        ("let a = y;", "let a = format!(\"{y}\");"),
        ("if x { drop(y); }", "if x { assert!(y > 0); drop(y); }"),
        ("println!(\"a\");", "println!(\"a\");\n    println!(\"b\");"),
        ("cfg_rt! { fn own() {} }", ""),
    ] {
        for (before, after) in [(one, other), (other, one)] {
            let kept = keeps_the_preparation(before, after);
            assert!(kept, "{before} to {after}");
        }
    }
    // Items of the body are compared.
    for item in ["use crate::Last;", "macro_rules! cfg_rt { () => {}; }"] {
        let after = format!("println!(\"x\");\n    {item}");
        assert!(!keeps_the_preparation("", &after), "{item}");
    }
}

#[test]
fn a_body_edit_adding_a_crate_path_reads_its_module_as_a_cold_build() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::a_body_edit_adding_a_crate_path_reads_its_module_as_a_cold_build"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );
    let manifest_path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let manifests = [PackageSource::new(
        &manifest_path,
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .with_identity(&fixture_file_key_1)];
    let lib = source_file("src/lib.rs", "pub mod a;\npub mod b;\npub mod c;\n");
    let callee = source_file("src/a.rs", "pub fn callee() -> u8 {\n    1\n}\n");
    let helper = source_file("src/c.rs", "pub fn helper() -> u8 {\n    7\n}\n");
    let before = source_file(
        "src/b.rs",
        "pub fn caller() -> u8 {\n    crate::a::callee()\n}\n",
    );
    let after = source_file(
        "src/b.rs",
        "pub fn caller() -> u8 {\n    crate::a::callee() + crate::c::helper()\n}\n",
    );
    let first = project_with_metadata(&[&lib, &callee, &before, &helper], &manifests, 1, None);
    let warm = project_with_metadata(
        &[&lib, &callee, &after, &helper],
        &manifests,
        2,
        Some(&first),
    );
    let cold = project_with_metadata(&[&lib, &callee, &after, &helper], &manifests, 2, None);
    assert_eq!(
        warm.static_uses().collect::<Vec<_>>(),
        cold.static_uses().collect::<Vec<_>>()
    );
    assert_eq!(static_outputs(&warm), static_outputs(&cold));
}

fn static_outputs(view: &WorkspaceSemantics) -> String {
    let resolution = &view.static_resolution;
    let targets = resolution.external.iter().map(|row| &row.target);
    let external_order = targets
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .flat_map(|target| {
            view.external_occurrence_order
                .for_target(&resolution.external, target)
        })
        .map(|row| (&row.target, &row.binding, row.callee_range))
        .collect::<Vec<_>>();
    format!(
        "{:?}",
        (
            view.static_occurrences().collect::<Vec<_>>(),
            &resolution.external,
            external_order,
            &resolution.edge_calls,
            &resolution.omitted,
            resolution.analyzed_sources,
            resolution.unavailable_sources,
            resolution.unresolved_sites,
        )
    )
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one ordered sequence of trees, each compared with its cold build"
)]
fn warm_publications_equal_cold_builds_across_edits_additions_removals_and_manifests() {
    let cargo = ProjectPath::new("Cargo.toml").expect("manifest path");
    let package = ProjectPath::new("package.json").expect("manifest path");
    let tsconfig = ProjectPath::new("tsconfig.json").expect("manifest path");
    let crate_first = "[package]\nname = 'first'\nversion = '0.1.0'";
    let crate_second = "[package]\nname = 'second'\nversion = '0.1.0'";
    let crate_dependent =
        "[package]\nname = 'second'\nversion = '0.1.0'\n[dependencies]\nserde = '1'";
    let package_first = r#"{ "name": "fixture", "type": "commonjs" }"#;
    let package_second = r#"{ "name": "fixture", "type": "module" }"#;
    let tsconfig_text = r#"{ "compilerOptions": { "baseUrl": "." } }"#;

    let lib = source_file(
        "src/lib.rs",
        "mod helper; pub fn start() { helper::ready(); }",
    );
    let lib_extra = source_file(
        "src/lib.rs",
        "mod extra; mod helper; pub fn start() { helper::ready(); extra::more(); }",
    );
    let helper = source_file("src/helper.rs", "pub fn ready() { inner(); } fn inner() {}");
    let helper_renamed = source_file(
        "src/helper.rs",
        "pub fn ready() { renamed(); } fn renamed() {}",
    );
    let extra = source_file("src/extra.rs", "pub fn more() { crate::helper::ready(); }");
    let lib_reexport = source_file(
        "src/lib.rs",
        "mod helper; pub use helper::ready; pub fn start() { ready(); }",
    );
    let lib_reexport_edited = source_file(
        "src/lib.rs",
        "mod helper; pub use helper::ready as go; pub fn start() { go(); }",
    );
    let lib_shape = source_file(
        "src/lib.rs",
        "mod helper; mod shape; use shape::Area; pub use helper::ready as go; \
         pub fn start() { go(); shape::Unit.area(); }",
    );
    let shape = source_file(
        "src/shape.rs",
        "pub trait Area { fn area(&self) -> u8; } pub struct Unit; \
         impl Area for Unit { fn area(&self) -> u8 { one() } } \
         fn one() -> u8 { 1 } fn two() -> u8 { 2 }",
    );
    let shape_edited = source_file(
        "src/shape.rs",
        "pub trait Area { fn area(&self) -> u8; } pub struct Unit; \
         impl Area for Unit { fn area(&self) -> u8 { two() } } \
         fn one() -> u8 { 1 } fn two() -> u8 { 2 }",
    );
    let lib_made = source_file(
        "src/lib.rs",
        "mod helper; mod made; mod shape; use serde::Serialize; use shape::Area; \
         pub use helper::ready as go; \
         pub fn start() { go(); shape::Unit.area(); made::first(); made::second(); }",
    );
    let made = source_file(
        "src/made.rs",
        "macro_rules! make { () => { pub fn first() {} }; } make!();",
    );
    let made_edited = source_file(
        "src/made.rs",
        "macro_rules! make { () => { pub fn second() {} }; } make!();",
    );
    let index = source_file(
        "index.ts",
        "import { run } from './util.js'; import { added } from './added.js'; \
         export function main() { run(); added(); }",
    );
    let index_moved = source_file(
        "index.ts",
        "import { run } from './utils.js'; import { added } from './added.js'; \
         export function main() { run(); added(); }",
    );
    let util = source_file(
        "util.ts",
        "export function run() { local(); } function local() {}",
    );
    let util_edited = source_file(
        "util.ts",
        "export function run() { other(); } function other() {}",
    );
    let utils = source_file(
        "utils.ts",
        "export function run() { other(); } function other() {}",
    );
    let added = source_file("added.ts", "export function added() { return 1; }");
    let removed = source_file(
        "removed.js",
        "const { run } = require('./util.js'); function call() { run(); } module.exports = call;",
    );
    let consumer = source_file(
        "consumer.ts",
        "import call from './removed.js'; export function use() { call(); }",
    );

    // Each step is a complete tree: its files, then the Cargo and package manifests.
    let steps: [(Vec<&IndexedFile>, &str, &str); 16] = [
        // The import of `added.ts` finds nothing yet.
        (
            vec![&lib, &helper, &index, &util, &removed, &consumer],
            crate_first,
            package_first,
        ),
        (
            vec![&lib, &helper, &index, &util_edited, &removed, &consumer],
            crate_first,
            package_first,
        ),
        // An addition that an earlier lookup missed.
        (
            vec![
                &lib,
                &helper,
                &index,
                &util_edited,
                &added,
                &removed,
                &consumer,
            ],
            crate_first,
            package_first,
        ),
        // A removal that another file reads.
        (
            vec![&lib, &helper, &index, &util_edited, &added, &consumer],
            crate_first,
            package_first,
        ),
        // A rename: the old path disappears, the new path appears, and the importer follows.
        (
            vec![&lib, &helper, &index_moved, &utils, &added, &consumer],
            crate_first,
            package_first,
        ),
        (
            vec![
                &lib,
                &helper_renamed,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_first,
            package_first,
        ),
        // A Rust addition and the module declaration that reaches it.
        (
            vec![
                &lib_extra,
                &helper_renamed,
                &extra,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_first,
            package_first,
        ),
        (
            vec![
                &lib_extra,
                &helper_renamed,
                &extra,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_second,
            package_second,
        ),
        // A Rust removal after the manifest edits.
        (
            vec![
                &lib,
                &helper_renamed,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_second,
            package_second,
        ),
        // A `pub use` re-export, then an edit of the name it exports.
        (
            vec![
                &lib_reexport,
                &helper_renamed,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_second,
            package_second,
        ),
        (
            vec![
                &lib_reexport_edited,
                &helper_renamed,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_second,
            package_second,
        ),
        // A trait implementation, then an edit of its method body.
        (
            vec![
                &lib_shape,
                &helper_renamed,
                &shape,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_second,
            package_second,
        ),
        (
            vec![
                &lib_shape,
                &helper_renamed,
                &shape_edited,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_second,
            package_second,
        ),
        // A macro definition, then an edit that changes the item it generates while the
        // file that calls both items stays the same.
        (
            vec![
                &lib_made,
                &helper_renamed,
                &made,
                &shape_edited,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_second,
            package_second,
        ),
        (
            vec![
                &lib_made,
                &helper_renamed,
                &made_edited,
                &shape_edited,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_second,
            package_second,
        ),
        // A `[dependencies]` edit that declares the crate `src/lib.rs` imports from.
        (
            vec![
                &lib_made,
                &helper_renamed,
                &made_edited,
                &shape_edited,
                &index_moved,
                &utils,
                &added,
                &consumer,
            ],
            crate_dependent,
            package_second,
        ),
    ];

    let mut previous: Option<WorkspaceSemantics> = None;
    for (step, (files, crate_manifest, package_manifest)) in steps.iter().enumerate() {
        let metadata = [
            captured_source(&cargo, crate_manifest),
            captured_source(&package, package_manifest),
            captured_source(&tsconfig, tsconfig_text),
        ];
        let revision = u64::try_from(step).expect("step") + 1;
        let at = format!("step {step}");
        let warm = project_with_metadata(files, &metadata, revision, previous.as_ref());
        let cold = project_with_metadata(files, &metadata, revision, None);
        assert_eq!(
            warm.graph().records(),
            cold.graph().records(),
            "records at {at}"
        );
        assert_eq!(
            warm.graph().edges(),
            cold.graph().edges(),
            "graph edges at {at}"
        );
        assert_eq!(
            warm.static_uses().collect::<Vec<_>>(),
            cold.static_uses().collect::<Vec<_>>(),
            "edges at {at}"
        );
        assert_eq!(
            static_outputs(&warm),
            static_outputs(&cold),
            "static resolution at {at}"
        );
        let replay = warm.static_resolution.replay.as_deref();
        let carried = replay
            .zip(
                previous
                    .as_ref()
                    .and_then(|previous| previous.static_resolution.replay.as_deref()),
            )
            .is_some_and(|(replay, previous)| replay.carries_rust_late_from(previous));
        // Every step but the last changes what the static pass answers; the
        // dependency edit names no source this fixture holds.
        if let Some(previous) = previous.as_ref() {
            assert_eq!(
                static_outputs(previous) != static_outputs(&warm),
                step != 15,
                "changed answers at {at}"
            );
        }
        let replay = replay.expect("retained replay inputs");
        // Only the ECMAScript edits leave every Rust input unchanged. After an edit that
        // changes the answer to no question the late passes repeat as well.
        let unchanged = (1..=4).contains(&step);
        assert!(carried || !unchanged, "late Rust at {at}");
        assert_eq!(
            replay.built_rust_namespaces, !unchanged,
            "namespaces at {at}"
        );
        previous = Some(warm);
    }
}

#[test]
fn a_configuration_flag_change_with_the_same_files_equals_its_cold_build() {
    let lib = source_file(
        "src/lib.rs",
        "mod helper; pub fn start() { helper::ready(); }",
    );
    let helper = source_file(
        "src/helper.rs",
        "#[cfg(feature = \"primary\")] pub fn ready() { first(); } \
         #[cfg(not(feature = \"primary\"))] pub fn ready() { second(); } \
         fn first() {} fn second() {}",
    );
    let files = [&lib, &helper];
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [captured_source(
        &manifest,
        "[package]\nname = 'first'\nversion = '0.1.0'\n[features]\nprimary = []\n",
    )];
    let metadata_keys = metadata.map(|source| crate::test_capture::captured_key(source.text()));
    let metadata = std::array::from_fn::<_, 1, _>(|index| {
        metadata[index].with_identity(&metadata_keys[index])
    });
    let language = Language::from_identity_segment("rust").expect("Rust language");
    let sources = files
        .iter()
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()))
        .collect::<Vec<_>>();
    let project = |flags: &[&str], revision, previous: Option<&WorkspaceSemantics>| {
        let input = ModulePlacementInput::project(
            &SymbolNamespace::Local,
            &language,
            &sources,
            &metadata,
            &[],
            ExactPackageLimits::new(16, 32_768),
        )
        .expect("captured context");
        let input = if flags.is_empty() {
            input
        } else {
            input
                .with_rust_configuration(&manifest, flags)
                .expect("captured flags")
        };
        WorkspaceSemantics::prepare_captured_project_facts_after(input, &files, revision, previous)
            .expect("captured admission")
            .build(previous.map(WorkspaceSemantics::graph))
            .expect("captured static semantics")
            .semantics
    };
    let primary = ["feature=\"primary\""];
    let steps: [&[&str]; 4] = [&[], &primary, &primary, &[]];
    let mut previous: Option<WorkspaceSemantics> = None;
    for (step, flags) in steps.into_iter().enumerate() {
        let revision = u64::try_from(step).expect("step") + 1;
        let warm = project(flags, revision, previous.as_ref());
        let cold = project(flags, revision, None);
        assert_eq!(
            warm.graph().records(),
            cold.graph().records(),
            "step {step}"
        );
        assert_eq!(
            warm.static_uses().collect::<Vec<_>>(),
            cold.static_uses().collect::<Vec<_>>(),
            "step {step}"
        );
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "step {step}");
        if let Some(previous) = previous.as_ref() {
            let carried = warm
                .static_resolution
                .replay
                .as_deref()
                .zip(previous.static_resolution.replay.as_deref())
                .is_some_and(|(replay, previous)| replay.carries_rust_late_from(previous));
            // Only the repeated flags leave the Rust context unchanged.
            assert_eq!(carried, step == 2, "late Rust at step {step}");
            assert_eq!(
                static_outputs(previous) != static_outputs(&warm),
                step != 2,
                "changed answers at step {step}"
            );
        }
        previous = Some(warm);
    }
}

#[test]
fn carried_late_rust_passes_keep_the_calls_an_extern_alias_recovers() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::carried_late_rust_passes_keep_the_calls_an_extern_alias_recovers"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let lib = source_file(
        "src/lib.rs",
        "extern crate self as me; mod helper; \
         pub fn start() { me::helper::ready(); me::finish(); } pub fn finish() {}",
    );
    let helper = source_file("src/helper.rs", "pub fn ready() {}");
    let before = source_file("index.ts", "export function initial() {}");
    let after = source_file("index.ts", "export function updated() {}");
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [
        PackageSource::new(&manifest, "[package]\nname = 'first'\nversion = '0.1.0'")
            .with_identity(&fixture_file_key_1),
    ];
    let first = project_with_metadata(&[&lib, &helper, &before], &metadata, 1, None);
    let warm = project_with_metadata(&[&lib, &helper, &after], &metadata, 2, Some(&first));
    let cold = project_with_metadata(&[&lib, &helper, &after], &metadata, 2, None);
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_same_uses(&warm, &cold);
    assert_eq!(static_outputs(&warm), static_outputs(&cold));
    let replay = warm
        .static_resolution
        .replay
        .as_deref()
        .expect("retained replay inputs");
    assert!(!replay.built_rust_namespaces);
    assert!(
        replay.carries_rust_late_from(
            first
                .static_resolution
                .replay
                .as_deref()
                .expect("captured replay")
        )
    );
}

#[test]
fn carried_rust_namespaces_are_built_when_a_rust_file_pass_runs_again() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::carried_rust_namespaces_are_built_when_a_rust_file_pass_runs_again"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

    let lib = source_file(
        "src/lib.rs",
        "mod helper; pub fn start() { helper::ready(); }",
    );
    let helper = source_file("src/helper.rs", "pub fn ready() { inner(); } fn inner() {}");
    let before = source_file("index.ts", "export function initial() {}");
    let after = source_file("index.ts", "export function updated() {}");
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [
        PackageSource::new(&manifest, "[package]\nname = 'first'\nversion = '0.1.0'")
            .with_identity(&fixture_file_key_1),
    ];
    let mut first = project_with_metadata(&[&lib, &helper, &before], &metadata, 1, None);
    // Without its held primary result, `src/lib.rs` runs again and reads the namespaces.
    Arc::get_mut(
        first
            .static_resolution
            .replay
            .as_mut()
            .expect("captured replay"),
    )
    .expect("unshared replay")
    .saturate_without("src/lib.rs");
    let warm = project_with_metadata(&[&lib, &helper, &after], &metadata, 2, Some(&first));
    let cold = project_with_metadata(&[&lib, &helper, &after], &metadata, 2, None);
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_same_uses(&warm, &cold);
    assert_eq!(static_outputs(&warm), static_outputs(&cold));
    let replay = warm
        .static_resolution
        .replay
        .as_deref()
        .expect("retained replay inputs");
    assert!(replay.built_rust_namespaces);
    // The late Rust passes read the same call sites from the evaluated primary pass.
    assert!(
        replay.carries_rust_late_from(
            first
                .static_resolution
                .replay
                .as_deref()
                .expect("captured replay")
        )
    );
}

/// Cargo compiles each file of `tests/` as its own crate, so `tests/common/mod.rs` belongs
/// to two. A body edit still replays every file that reads nothing of the edited one, and
/// every tree equals its cold build, whichever crates declare the module.
#[test]
fn a_body_edit_beside_a_module_of_two_crates_replays_the_other_files() {
    const USES_COMMON: &str = "mod common;\nfn runs() { common::ready(); }\n";
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    )];
    let build = |files: &[&IndexedFile], revision, previous: Option<&WorkspaceSemantics>| {
        let warm = project_with_metadata(files, &metadata, revision, previous);
        let cold = project_with_metadata(files, &metadata, revision, None);
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold));
        let replay = warm.static_resolution.replay.as_deref().expect("a record");
        let counts = (replay.recomputed_rust, replay.reused_rust);
        (warm, counts)
    };
    let lib = source_file("src/lib.rs", "pub mod edited;\npub mod other;\n");
    let other = source_file("src/other.rs", "pub fn alone() { inner(); } fn inner() {}");
    let first = source_file("tests/first.rs", USES_COMMON);
    let second = source_file("tests/second.rs", USES_COMMON);
    let third = source_file("tests/third.rs", USES_COMMON);
    let edited = source_file("src/edited.rs", "pub fn one() { two(); } pub fn two() {}");
    let edited_after = source_file(
        "src/edited.rs",
        "pub fn one() { two(); two(); } pub fn two() {}",
    );
    let common = source_file(
        "tests/common/mod.rs",
        "pub fn ready() { inner(); } fn inner() {}",
    );
    let common_after = source_file(
        "tests/common/mod.rs",
        "pub fn ready() { inner(); inner(); } fn inner() {}",
    );

    let (cold, _) = build(&[&edited, &lib, &other, &common, &first, &second], 1, None);
    assert!(
        cold.static_resolution.rust_shared_start.is_some(),
        "the second crate states uses of its own"
    );
    let (body, counts) = build(
        &[&edited_after, &lib, &other, &common, &first, &second],
        2,
        Some(&cold),
    );
    assert_eq!(counts, (1, 5), "(recomputed, replayed)");
    let (shared, (_, replayed)) = build(
        &[&edited_after, &lib, &other, &common_after, &first, &second],
        3,
        Some(&body),
    );
    assert!(
        replayed >= 3,
        "src/ reads nothing of the module: {replayed}"
    );
    let (added, _) = build(
        &[
            &edited_after,
            &lib,
            &other,
            &common_after,
            &first,
            &second,
            &third,
        ],
        4,
        Some(&shared),
    );
    let (single, _) = build(
        &[&edited_after, &lib, &other, &common_after, &first],
        5,
        Some(&added),
    );
    let _ = build(
        &[&edited_after, &lib, &other, &common_after, &first, &second],
        6,
        Some(&single),
    );
}

/// An edit outside of Rust takes over the Rust namespaces, also beside a module of two crates,
/// and the uses that module states in the second one. An edit of the module, and another crate
/// that declares it, build them again.
#[test]
fn an_edit_outside_of_rust_takes_over_a_module_of_two_crates() {
    const USES_COMMON: &str = "mod common;\nfn runs() { common::ready(); }\n";
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    )];
    let lib = source_file("src/lib.rs", "pub fn alone() { inner(); } fn inner() {}");
    let first = source_file("tests/first.rs", USES_COMMON);
    let second = source_file("tests/second.rs", USES_COMMON);
    let third = source_file("tests/third.rs", USES_COMMON);
    let common = |body: &str| {
        let text = format!("pub fn ready() {{ {body} }} fn inner() {{}} fn other() {{}}");
        source_file("tests/common/mod.rs", &text)
    };
    let page = |body: &str| {
        let text = format!("function draw() {{ {body} }}\nfunction one() {{}}\n");
        source_file("web/page.ts", &text)
    };
    let (common, common_after) = (common("inner();"), common("other();"));
    let pages = ["one();", "one(); one();", "draw();", ""].map(page);
    let two = [&lib, &common, &first, &second];
    let edited = [&lib, &common_after, &first, &second];
    let three = [&lib, &common_after, &first, &second, &third];
    // The Rust files, the page, and whether the namespaces are built.
    let steps: [(&[&IndexedFile], &IndexedFile, bool); 7] = [
        (&two, &pages[0], true),
        (&two, &pages[1], false),
        (&two, &pages[2], false),
        (&edited, &pages[2], true),
        (&edited, &pages[3], false),
        (&three, &pages[0], true),
        (&three, &pages[1], false),
    ];
    let mut previous: Option<WorkspaceSemantics> = None;
    for (step, (rust, page, is_built)) in steps.into_iter().enumerate() {
        let files = rust.iter().copied().chain([page]).collect::<Vec<_>>();
        let revision = u64::try_from(step).expect("step") + 1;
        let warm = project_with_metadata(&files, &metadata, revision, previous.as_ref());
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(
            warm.graph().records(),
            cold.graph().records(),
            "step {step}"
        );
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "step {step}");
        assert!(
            warm.static_resolution.rust_shared_start.is_some(),
            "the other crates state uses of their own at step {step}"
        );
        let replay = warm.static_resolution.replay.as_deref().expect("a record");
        assert_eq!(replay.built_rust_namespaces, is_built, "step {step}");
        previous = Some(warm);
    }
}

/// A library, and two test crates that both compile `tests/common/mod.rs`.
fn two_test_crates() -> [IndexedFile; 3] {
    const USES_COMMON: &str = "mod common;\nfn runs() { common::ready(); }\n";
    [
        source_file("src/lib.rs", "pub fn alone() { inner(); } fn inner() {}"),
        source_file("tests/first.rs", USES_COMMON),
        source_file("tests/second.rs", USES_COMMON),
    ]
}

/// The texts one TypeScript file has after another.
fn edited_page() -> [IndexedFile; 4] {
    ["one();", "one(); one();", "draw();", ""].map(|body| {
        let text = format!("function draw() {{ {body} }}\nfunction one() {{}}\n");
        source_file("web/page.ts", &text)
    })
}

/// A manifest edit that gives the library another name builds the namespaces again, and
/// states the uses of a module of two crates again. The edits behind it take over the new ones.
#[test]
fn a_manifest_edit_beside_a_module_of_two_crates_builds_the_namespaces_again() {
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let [lib, first, second] = two_test_crates();
    let common = source_file(
        "tests/common/mod.rs",
        "pub fn ready() { inner(); app::alone(); } fn inner() {}",
    );
    let pages = edited_page();
    // The name of the library, the page, and whether the namespaces are built.
    let steps = [
        ("app", 0, true),
        ("app", 1, false),
        ("tool", 1, true),
        ("tool", 2, false),
        ("app", 2, true),
        ("app", 3, false),
    ];
    // Only the pass over the shared sources names the function a Rust call stands in.
    let reaches_library = |view: &WorkspaceSemantics| {
        view.static_occurrences().any(|row| {
            let declared = row.target_binding.as_ref();
            row.role == rift_core::ReferenceRole::Call
                && row.edge_from.is_some()
                && row.binding.unit().key().as_str() == "tests/common/mod.rs"
                && declared.is_some_and(|to| to.unit().key().as_str() == "src/lib.rs")
        })
    };
    let mut previous: Option<WorkspaceSemantics> = None;
    for (revision, (name, page, is_built)) in (1..).zip(steps) {
        let text = format!("[package]\nname = '{name}'\nversion = '0.1.0'\nedition = '2021'\n");
        let metadata = [PackageSource::new(&manifest, &text)];
        let files = [&lib, &common, &first, &second, &pages[page]];
        let warm = project_with_metadata(&files, &metadata, revision, previous.as_ref());
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(warm.graph().records(), cold.graph().records());
        assert_same_uses(&warm, &cold);
        assert_eq!(
            static_outputs(&warm),
            static_outputs(&cold),
            "revision {revision}"
        );
        // `app` names the library only while the manifest says so.
        assert_eq!(reaches_library(&warm), name == "app", "revision {revision}");
        let replay = warm.static_replay().expect("a record");
        assert_eq!(
            replay.built_rust_namespaces, is_built,
            "revision {revision}"
        );
        previous = Some(warm);
    }
}

/// A worktree takes over the namespaces of its base while its Rust files are those of the
/// base, and says the same as a new build when they are not.
#[test]
fn a_worktree_takes_over_the_namespaces_beside_a_module_of_two_crates() {
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    )];
    let [lib, first, second] = two_test_crates();
    let common = ["inner();", "other();"].map(|body| {
        let text = format!("pub fn ready() {{ {body} }} fn inner() {{}} fn other() {{}}");
        source_file("tests/common/mod.rs", &text)
    });
    let pages = edited_page();
    let tree = |module: usize, page: usize| {
        let module = &common[module];
        [&lib, module, &first, &second, &pages[page]]
    };
    let base = project_with_metadata(&tree(0, 0), &metadata, 1, None);
    // The module, the page, and whether the namespaces are built where the worktree has to
    // take them over or cannot.
    let steps = [
        (0, 1, Some(false)),
        (0, 2, Some(false)),
        (1, 2, Some(true)),
        (1, 3, None),
        (0, 3, None),
        (0, 1, Some(false)),
    ];
    let mut earlier: Option<OverlaidProject> = None;
    for (revision, (module, page, is_built)) in (2..).zip(steps) {
        let files = tree(module, page);
        let edited = [
            (module != 0).then(|| common[module].path().clone()),
            (page != 0).then(|| pages[page].path().clone()),
        ];
        let changed = edited.into_iter().flatten().collect();
        let follows = (&base, earlier.as_ref());
        let warm = OverlaidProject::build(&files, &metadata, revision, follows, &changed);
        let fresh = project_with_metadata(&files, &metadata, revision, None);
        let step = format!("revision {revision}");
        warm.assert_states_the_tree(&base, &Stated::by(&fresh), &step);
        if let Some(is_built) = is_built {
            let replay = warm.semantics.static_replay().expect("a record");
            assert_eq!(replay.built_rust_namespaces, is_built, "{step}");
        }
        earlier = Some(warm);
    }
}

/// A Rust pass that runs again after a takeover builds the namespaces on first use. They hold
/// a module of two crates in both, and the uses it states stay the ones taken over.
#[test]
fn a_pass_beside_a_module_of_two_crates_runs_again_after_a_takeover() {
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    )];
    let [lib, first, second] = two_test_crates();
    let common = source_file(
        "tests/common/mod.rs",
        "pub fn ready() { inner(); } fn inner() {}",
    );
    let pages = edited_page();
    let tree = |page: usize| [&lib, &common, &first, &second, &pages[page]];
    for path in ["tests/common/mod.rs", "tests/first.rs", "tests/second.rs"] {
        let mut before = project_with_metadata(&tree(0), &metadata, 1, None);
        // Without its held result the primary pass of the file runs again.
        let replay = before.static_resolution.replay.as_mut().expect("a record");
        Arc::get_mut(replay)
            .expect("unshared replay")
            .saturate_without(path);
        let warm = project_with_metadata(&tree(1), &metadata, 2, Some(&before));
        let cold = project_with_metadata(&tree(1), &metadata, 2, None);
        assert_eq!(warm.graph().records(), cold.graph().records(), "{path}");
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{path}");
        let replay = warm.static_replay().expect("a record");
        assert!(replay.built_rust_namespaces, "{path}");
        let held = before.static_replay().expect("a record");
        assert!(replay.takes_shared_uses_from(held), "{path}");
    }
}

/// An edit in a function body moves what the file declares below it, and nothing else that
/// the imports of the tree follow from. They are taken over, also beside a module that
/// several crates compile. Tests compare them with freshly built ones in every publication
/// that follows another (`Namespaces::check_prepared`).
#[test]
fn a_body_edit_takes_over_the_imports() {
    // `first` stands above every other declaration, so its body moves them all.
    let shapes = |body: &str| {
        let text = format!(
            "pub fn first() -> Shape {{\n    {body}\n    Shape {{ size: Size }}\n}}\n\
             pub struct Shape {{ pub size: Size }}\npub struct Size;\n\
             impl Size {{ pub fn grow(&self) -> Size {{ Size }} }}\n\
             impl Shape {{ pub fn size(&self) -> Size {{ Size }} }}\n\
             pub fn scale() -> Size {{ Size }}\n"
        );
        local_file("src/shapes.rs", &text)
    };
    let common = |body: &str| {
        let text = format!(
            "pub fn ready() -> Here {{\n    {body}\n    Here {{ part: Part }}\n}}\n\
             pub struct Here {{ pub part: Part }}\npub struct Part;\n\
             impl Here {{ pub fn act(&self) -> Part {{ Part }} }}\n\
             impl Part {{ pub fn turn(&self) {{}} }}\n"
        );
        local_file("tests/common/mod.rs", &text)
    };
    // The re-export names a declaration that the edit above it moves.
    let lib = local_file(
        "src/lib.rs",
        "pub mod shapes;\nmod apart;\nmod user;\npub use crate::shapes::scale;\npub use crate::shapes::*;\n",
    );
    let user = local_file(
        "src/user.rs",
        "use crate::shapes::{first, Shape};\npub struct Holder { shape: Shape }\n\
         impl Holder { pub fn read(&self) { self.shape.size.grow(); self.shape.size().grow(); } }\n\
         pub fn run() { first().size().grow(); first().size.grow(); crate::scale().grow(); }\n",
    );
    let apart = local_file(
        "src/apart.rs",
        "fn helper() -> u8 { 3 }\npub fn alone() -> u8 { helper() }\n",
    );
    let test = |name: &str| {
        let text = "mod common;\nfn runs() { common::ready().act().turn(); common::ready().part.turn(); }\n";
        local_file(name, text)
    };
    let tests = [test("tests/first.rs"), test("tests/second.rs")];
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    )];
    // The body of `first`, that of `ready`, and whether the tables are taken over.
    let steps = [
        ("", "", false),
        ("let one = 1; drop(one);", "", true),
        ("let one = 1; drop(one);", "let one = 1; drop(one);", true),
        ("scale().grow();", "", true),
        // An item in the body is a declaration of its own.
        ("fn inner() -> Size { Size } inner().grow();", "", false),
        (
            "fn inner() -> Size { Size } inner().grow(); inner();",
            "",
            true,
        ),
        ("fn inner() -> Shape { first() } inner().size();", "", false),
        // The same declarations, of which one implements another type now.
        (
            "use self::Size as Own; impl Own { fn more(&self) {} }",
            "",
            false,
        ),
        (
            "use self::Shape as Own; impl Own { fn more(&self) {} }",
            "",
            false,
        ),
        ("", "", false),
    ];
    // Every text is parsed once: a file a step leaves alone keeps its facts.
    let shapes = files_by_text(steps.map(|(first, _, _)| first), shapes);
    let common = files_by_text(steps.map(|(_, ready, _)| ready), common);
    for shared in [false, true] {
        let mut previous: Option<WorkspaceSemantics> = None;
        for (revision, step) in (1..).zip(steps) {
            let (shapes, common) = (&shapes[step.0], &common[step.1]);
            let mut files = vec![&lib, shapes, &user, &apart];
            if shared {
                files.extend([common, &tests[0], &tests[1]]);
            }
            let warm = project_with_metadata(&files, &metadata, revision, previous.as_ref());
            let cold = project_with_metadata(&files, &metadata, revision, None);
            assert_eq!(static_outputs(&warm), static_outputs(&cold), "{step:?}");
            assert_same_uses(&warm, &cold);
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            let kept = step.2;
            assert_eq!(
                replay.rust_import_steps() == 0,
                kept,
                "{step:?}, with a module of several crates: {shared}"
            );
            if previous.is_some() {
                // The edited file, and another edited one or the one that names its types.
                let looked_up = replay.rust_member_steps();
                assert!(looked_up <= 2, "{step:?}: {looked_up} files");
                assert!(
                    replay.reused_rust > 0,
                    "{step:?}: the file apart runs again"
                );
            }
            previous = Some(warm);
        }
    }
}

/// A module file of several crates states its items once for each. An edit of it, of another
/// file, and a crate that joins or leaves update these rows, and every step equals a cold
/// build. The passes of a file that reads nothing of the module stay. Tests compare the
/// updated rows with freshly stated ones in every publication (`StatedRows::check_update`).
#[test]
fn an_update_beside_a_module_of_several_crates_equals_a_cold_build() {
    const READS: &str = concat!(
        "mod common;\n",
        "fn runs() { common::ready().act(); }\n",
        "fn reads(kind: common::Kind) -> u32 { drop(kind); common::LIMIT }\n",
    );
    const COMMON: [&str; 4] = [
        concat!(
            "pub const LIMIT: u32 = 1;\npub struct Kind;\npub struct Here;\n",
            "impl Here { pub fn act(&self) {} }\npub fn ready() -> Here { Here }\n",
        ),
        // Another declaration at each key.
        concat!(
            "pub fn first() {}\npub static LIMIT: u32 = 1;\npub enum Kind { One }\n",
            "pub struct Here;\nimpl Here { pub fn act(&self) {} }\n",
            "pub fn ready() -> Here { Here }\n",
        ),
        // Two declarations of one key, and one that is gone.
        concat!(
            "pub struct Kind;\npub enum Kind { One }\npub struct Here;\n",
            "impl Here { pub fn act(&self) {} }\npub fn ready() -> Here { Here }\n",
        ),
        // Items that only an unknown condition admits.
        concat!(
            "#[cfg(custom)]\npub const LIMIT: u32 = 1;\npub struct Kind;\npub struct Here;\n",
            "impl Here { pub fn act(&self) {} }\npub fn ready() -> Here { Here }\n",
        ),
    ];
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    )];
    let common = COMMON.map(|text| source_file("tests/common/mod.rs", text));
    let lib = [
        "pub fn alone() { inner(); }\nfn inner() {}\n",
        "pub fn alone() { inner(); }\nfn inner() {}\npub fn more() {}\n",
    ]
    .map(|text| source_file("src/lib.rs", text));
    let readers = ["tests/first.rs", "tests/second.rs", "tests/third.rs"]
        .map(|path| source_file(path, READS));
    let away = source_file("tests/second.rs", "fn runs() {}\n");
    let [first, second, third] = &readers;
    // What the module file and the library hold, and the other test files.
    let steps: [(&str, usize, usize, &[&IndexedFile]); 10] = [
        ("two crates", 0, 0, &[first, second]),
        ("the library", 0, 1, &[first, second]),
        ("other declarations", 1, 1, &[first, second]),
        ("a third crate", 1, 1, &[first, second, third]),
        (
            "an ambiguous and a missing key",
            2,
            1,
            &[first, second, third],
        ),
        (
            "a crate lets go of the module",
            2,
            1,
            &[first, &away, third],
        ),
        ("an unknown condition", 3, 1, &[first, &away, third]),
        ("one crate", 3, 0, &[first, &away]),
        ("two crates and an edit", 0, 0, &[first, second]),
        ("no crate", 0, 0, &[&away]),
    ];
    let mut previous: Option<WorkspaceSemantics> = None;
    let mut held_library = None;
    for (revision, (step, module, library, tests)) in (1..).zip(steps) {
        let mut files = vec![&lib[library], &common[module]];
        files.extend(tests);
        let warm = project_with_metadata(&files, &metadata, revision, previous.as_ref());
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{step}");
        assert_same_uses(&warm, &cold);
        if step == "the library" {
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            assert!(replay.reused_rust_module_files >= 2, "{step}");
        }
        if held_library.replace(library) == Some(library) {
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            assert!(replay.reused_rust > 0, "{step}: the library runs again");
        }
        if module == 1 {
            let earlier = previous.as_ref().map(static_outputs);
            assert_ne!(earlier, Some(static_outputs(&warm)), "{step}");
        }
        previous = Some(warm);
    }
}

/// One edit between two Rust trees that share the files in `kept`.
struct RustEdit {
    name: &'static str,
    manifests: &'static [(&'static str, &'static str)],
    kept: &'static [(&'static str, &'static str)],
    before: &'static [(&'static str, &'static str)],
    after: &'static [(&'static str, &'static str)],
}

const APP: (&str, &str) = (
    "Cargo.toml",
    "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
);
const APP_LIB: (&str, &str) = (
    "src/lib.rs",
    "pub mod a;\npub mod b;\npub mod deep;\npub mod user;\n",
);
/// Reads nothing of any edited file.
const DEEP: (&str, &str) = ("src/deep.rs", "pub mod leaf;\n");
const LEAF: (&str, &str) = (
    "src/deep/leaf.rs",
    "pub fn alone() { inner(); } fn inner() {}",
);

const RUST_EDITS: &[RustEdit] = &[
    RustEdit {
        name: "the end of a re-export chain",
        manifests: &[APP],
        kept: &[
            APP_LIB,
            DEEP,
            LEAF,
            ("src/a.rs", "pub use crate::b::item;\n"),
            (
                "src/user.rs",
                "use crate::a::item;\npub fn run() { item(); }\n",
            ),
        ],
        before: &[("src/b.rs", "pub fn item() {}\n")],
        after: &[("src/b.rs", "pub fn other() {}\n")],
    },
    RustEdit {
        name: "the middle of a re-export chain",
        manifests: &[APP],
        kept: &[
            APP_LIB,
            DEEP,
            LEAF,
            ("src/b.rs", "pub fn first() {}\npub fn second() {}\n"),
            (
                "src/user.rs",
                "use crate::a::item;\npub fn run() { item(); crate::a::item(); }\n",
            ),
        ],
        before: &[("src/a.rs", "pub use crate::b::first as item;\n")],
        after: &[("src/a.rs", "pub use crate::b::second as item;\n")],
    },
    RustEdit {
        name: "a name a glob reaches",
        manifests: &[APP],
        kept: &[
            APP_LIB,
            DEEP,
            LEAF,
            ("src/a.rs", "pub use crate::b::*;\n"),
            (
                "src/user.rs",
                "use crate::b::*;\npub fn run() { item(); late(); crate::a::late(); }\n",
            ),
        ],
        before: &[("src/b.rs", "pub fn item() {}\n")],
        after: &[("src/b.rs", "pub fn item() {}\npub fn late() {}\n")],
    },
    RustEdit {
        name: "a second glob with the same name",
        manifests: &[APP],
        kept: &[
            APP_LIB,
            DEEP,
            LEAF,
            ("src/b.rs", "pub fn item() {}\n"),
            (
                "src/user.rs",
                "use crate::a::*;\nuse crate::b::*;\npub fn run() { item(); }\n",
            ),
        ],
        before: &[("src/a.rs", "pub fn apart() {}\n")],
        after: &[("src/a.rs", "pub fn apart() {}\npub fn item() {}\n")],
    },
    RustEdit {
        name: "a path no file declared",
        manifests: &[APP],
        kept: &[
            APP_LIB,
            DEEP,
            LEAF,
            ("src/a.rs", "pub fn apart() {}\n"),
            (
                "src/user.rs",
                "pub fn run() { crate::b::Made::new().act(); crate::b::late(); }\n",
            ),
        ],
        before: &[("src/b.rs", "fn apart() {}\n")],
        after: &[(
            "src/b.rs",
            "pub struct Made;\nimpl Made {\n    pub fn new() -> Self { Self }\n    \
             pub fn act(&self) {}\n}\npub fn late() {}\n",
        )],
    },
    RustEdit {
        name: "an exported macro",
        manifests: &[APP],
        kept: &[
            APP_LIB,
            DEEP,
            LEAF,
            ("src/a.rs", "pub fn apart() {}\n"),
            (
                "src/user.rs",
                "use crate::shout;\npub fn run() { shout!(); crate::shout!(); }\n",
            ),
        ],
        before: &[(
            "src/b.rs",
            "#[macro_export]\nmacro_rules! shout { () => {}; }\n",
        )],
        after: &[(
            "src/b.rs",
            "#[macro_export]\nmacro_rules! whisper { () => {}; }\n",
        )],
    },
    RustEdit {
        name: "a trait implementation in another crate",
        manifests: &[
            ("Cargo.toml", "[workspace]\nmembers = ['app', 'kit']\n"),
            (
                "app/Cargo.toml",
                "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
                 [dependencies]\nkit = { path = '../kit' }\n",
            ),
            (
                "kit/Cargo.toml",
                "[package]\nname = 'kit'\nversion = '0.1.0'\nedition = '2021'\n",
            ),
        ],
        kept: &[
            (
                "app/src/lib.rs",
                "pub mod imp;\npub mod user;\npub struct Local;\n",
            ),
            (
                "app/src/user.rs",
                "use kit::Act;\npub fn run(value: crate::Local) { value.act(); }\n",
            ),
            (
                "kit/src/lib.rs",
                "pub mod deep;\npub trait Act { fn act(&self); }\n",
            ),
            (
                "kit/src/deep.rs",
                "pub fn alone() { inner(); } fn inner() {}",
            ),
        ],
        before: &[("app/src/imp.rs", "fn apart() {}\n")],
        after: &[(
            "app/src/imp.rs",
            "impl kit::Act for crate::Local { fn act(&self) {} }\n",
        )],
    },
    RustEdit {
        name: "a mod line with its file",
        manifests: &[APP],
        kept: &[
            DEEP,
            LEAF,
            ("src/a.rs", "pub fn apart() {}\n"),
            ("src/b.rs", "pub fn item() {}\n"),
            (
                "src/user.rs",
                "use crate::b::item;\npub fn run() { item(); crate::extra::more(); }\n",
            ),
        ],
        before: &[APP_LIB],
        after: &[
            (
                "src/lib.rs",
                "pub mod a;\npub mod b;\npub mod deep;\npub mod extra;\npub mod user;\n",
            ),
            ("src/extra.rs", "pub fn more() {}\n"),
        ],
    },
    RustEdit {
        name: "a declaration in a module of two crates",
        manifests: &[APP],
        kept: &[
            APP_LIB,
            DEEP,
            LEAF,
            ("src/a.rs", "pub fn apart() {}\n"),
            ("src/b.rs", "pub fn item() {}\n"),
            ("src/user.rs", "pub fn run() { crate::b::item(); }\n"),
            (
                "tests/first.rs",
                "mod common;\nfn runs() { common::ready(); common::late(); }\n",
            ),
            (
                "tests/second.rs",
                "mod common;\nfn runs() { common::ready(); }\n",
            ),
        ],
        before: &[("tests/common/mod.rs", "pub fn ready() {}\n")],
        after: &[(
            "tests/common/mod.rs",
            "pub fn ready() {}\npub fn late() {}\n",
        )],
    },
    // Every address of both files goes to the other one. `two` is found where it was not.
    RustEdit {
        name: "two module files that change places",
        manifests: &[APP],
        kept: &[
            DEEP,
            LEAF,
            ("src/a.rs", "pub fn item() {}\npub fn one() {}\n"),
            ("src/b.rs", "pub fn item() {}\npub fn two() {}\n"),
            (
                "src/user.rs",
                "pub fn run() { crate::a::item(); crate::b::item(); crate::a::one(); crate::a::two(); }\n",
            ),
        ],
        before: &[APP_LIB],
        after: &[(
            "src/lib.rs",
            "#[path = \"b.rs\"]\npub mod a;\n#[path = \"a.rs\"]\npub mod b;\npub mod deep;\npub mod user;\n",
        )],
    },
    RustEdit {
        name: "a module file that moves into a folder",
        manifests: &[APP],
        kept: &[
            APP_LIB,
            DEEP,
            LEAF,
            ("src/a.rs", "pub use crate::b::item;\n"),
            (
                "src/user.rs",
                "pub fn run() { crate::a::item(); crate::b::item(); }\n",
            ),
        ],
        before: &[("src/b.rs", "pub fn item() {}\n")],
        after: &[("src/b/mod.rs", "pub fn item() {}\n")],
    },
];

/// An edit that adds or removes declarations resolves the files again that asked for them,
/// also where they found none before, and replays a file that reads none of them.
#[test]
fn a_declaration_edit_equals_a_cold_build_and_replays_the_files_apart() {
    for edit in RUST_EDITS {
        let parsed = |files: &[(&'static str, &str)]| {
            files
                .iter()
                .map(|&(path, text)| (path, source_file(path, text)))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let kept = parsed(edit.kept);
        let trees = [edit.before, edit.after].map(parsed);
        let paths = edit
            .manifests
            .iter()
            .map(|(path, _)| ProjectPath::new(*path).expect("manifest path"))
            .collect::<Vec<_>>();
        let metadata = paths
            .iter()
            .zip(edit.manifests)
            .map(|(path, (_, text))| PackageSource::new(path, text))
            .collect::<Vec<_>>();
        // The unchanged files keep their parsed facts, as a publication after an edit does.
        let build = |tree: usize, revision, previous: Option<&WorkspaceSemantics>| {
            let files = kept
                .iter()
                .chain(&trees[tree])
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_values()
                .collect::<Vec<_>>();
            project_with_metadata(&files, &metadata, revision, previous)
        };
        let first = build(0, 1, None);
        let edited = build(1, 2, Some(&first));
        let reverted = build(0, 3, Some(&edited));
        for (warm, cold, step) in [
            (&edited, build(1, 2, None), "edited"),
            (&reverted, build(0, 3, None), "reverted"),
        ] {
            let name = edit.name;
            assert_eq!(
                warm.graph().records(),
                cold.graph().records(),
                "{name}, {step}"
            );
            assert_same_uses(warm, &cold);
            assert_eq!(
                static_outputs(warm),
                static_outputs(&cold),
                "{name}, {step}"
            );
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            assert!(replay.reused_rust > 0, "{name}, {step}");
        }
    }
}

/// One edit of the manifests, or of the files Cargo finds targets in.
struct ManifestEdit {
    name: &'static str,
    app: [&'static str; 2],
    kit: [&'static str; 2],
    /// A file only the edited tree has.
    added: Option<(&'static str, &'static str)>,
    /// How many Rust files at most are resolved again.
    recomputed_max: usize,
}

const APP_MANIFEST: &str = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
    [dependencies]\nkit = { path = '../kit' }\n";
const KIT_MANIFEST: &str = "[package]\nname = 'kit'\nversion = '0.1.0'\nedition = '2021'\n\
    [features]\nextra = []\n";

/// Two packages. In `app`, `calls.rs` reaches the other package, `outside.rs` a package of
/// the registry, and `alone.rs` neither. In `kit`, `gated.rs` has a conditional item.
const MANIFEST_FILES: &[(&str, &str)] = &[
    (
        "app/src/lib.rs",
        "pub mod alone;\npub mod calls;\npub mod outside;\n",
    ),
    ("app/src/alone.rs", "pub struct Alone;\n"),
    (
        "app/src/calls.rs",
        "pub fn run() { kit::gated::always(); kit::gated::more(); }\n",
    ),
    (
        "app/src/outside.rs",
        "use other::Thing;\npub struct Holder(pub Thing);\n",
    ),
    ("kit/src/lib.rs", "pub mod deep;\npub mod gated;\n"),
    (
        "kit/src/deep.rs",
        "pub fn deep() { inner(); }\nfn inner() {}\n",
    ),
    (
        "kit/src/gated.rs",
        "pub fn always() {}\n#[cfg(feature = \"extra\")]\npub fn more() {}\n",
    ),
];

const MANIFEST_EDITS: &[ManifestEdit] = &[
    ManifestEdit {
        name: "a comment",
        app: [
            APP_MANIFEST,
            "# A comment.\n[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
             [dependencies]\nkit = { path = '../kit' }\n",
        ],
        kit: [KIT_MANIFEST; 2],
        added: None,
        recomputed_max: 0,
    },
    ManifestEdit {
        name: "the version and a description",
        app: [APP_MANIFEST; 2],
        kit: [
            KIT_MANIFEST,
            "[package]\nname = 'kit'\nversion = '0.2.0'\ndescription = 'A kit.'\n\
             edition = '2021'\n[features]\nextra = []\n",
        ],
        added: None,
        recomputed_max: 0,
    },
    // The file with the conditional item, its caller, and the file that declares it.
    ManifestEdit {
        name: "a default feature",
        app: [APP_MANIFEST; 2],
        kit: [
            KIT_MANIFEST,
            "[package]\nname = 'kit'\nversion = '0.1.0'\nedition = '2021'\n\
             [features]\ndefault = ['extra']\nextra = []\n",
        ],
        added: None,
        recomputed_max: 3,
    },
    // The file that names the package.
    ManifestEdit {
        name: "a dependency from the registry",
        app: [
            APP_MANIFEST,
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
             [dependencies]\nkit = { path = '../kit' }\nother = '1'\n",
        ],
        kit: [KIT_MANIFEST; 2],
        added: None,
        recomputed_max: 1,
    },
    // The file with calls into the package.
    ManifestEdit {
        name: "a local dependency",
        app: [
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
            APP_MANIFEST,
        ],
        kit: [KIT_MANIFEST; 2],
        added: None,
        recomputed_max: 1,
    },
    // The file with calls into the package by the name it had.
    ManifestEdit {
        name: "another name of a local dependency",
        app: [
            APP_MANIFEST,
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
             [dependencies]\ntools = { path = '../kit', package = 'kit' }\n",
        ],
        kit: [KIT_MANIFEST; 2],
        added: None,
        recomputed_max: 1,
    },
    // The files of the renamed package and the file with calls into it.
    ManifestEdit {
        name: "the name of a package",
        app: [
            APP_MANIFEST,
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
             [dependencies]\nkit = { path = '../kit', package = 'tools' }\n",
        ],
        kit: [
            KIT_MANIFEST,
            "[package]\nname = 'tools'\nversion = '0.1.0'\nedition = '2021'\n\
             [features]\nextra = []\n",
        ],
        added: None,
        recomputed_max: 4,
    },
    // Every file of the package may read its paths otherwise.
    ManifestEdit {
        name: "an edition",
        app: [
            APP_MANIFEST,
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2015'\n\
             [dependencies]\nkit = { path = '../kit' }\n",
        ],
        kit: [KIT_MANIFEST; 2],
        added: None,
        recomputed_max: 4,
    },
    // The new file alone.
    ManifestEdit {
        name: "a new integration test",
        app: [APP_MANIFEST; 2],
        kit: [KIT_MANIFEST; 2],
        added: Some(("kit/tests/new.rs", "fn runs() { kit::deep::deep(); }\n")),
        recomputed_max: 1,
    },
    ManifestEdit {
        name: "a new example in a folder",
        app: [APP_MANIFEST; 2],
        kit: [KIT_MANIFEST; 2],
        added: Some((
            "app/examples/shown/main.rs",
            "fn main() { app::calls::run(); }\n",
        )),
        recomputed_max: 1,
    },
];

/// After an edit of a manifest only the files whose conditional items, crate or packages it
/// changes are resolved again, and the result equals a build from nothing.
#[test]
fn a_manifest_edit_equals_a_cold_build_and_resolves_only_who_asked() {
    const WORKSPACE: &str = "[workspace]\nmembers = ['app', 'kit']\n";
    let paths = ["Cargo.toml", "app/Cargo.toml", "kit/Cargo.toml"]
        .map(|path| ProjectPath::new(path).expect("manifest path"));
    let kept = MANIFEST_FILES
        .iter()
        .map(|&(path, text)| (path, source_file(path, text)))
        .collect::<std::collections::BTreeMap<_, _>>();
    for edit in MANIFEST_EDITS {
        let name = edit.name;
        let added = edit
            .added
            .map(|(path, text)| (path, source_file(path, text)));
        let build = |tree: usize, revision, previous: Option<&WorkspaceSemantics>| {
            let texts = [WORKSPACE, edit.app[tree], edit.kit[tree]];
            let metadata = paths
                .iter()
                .zip(texts)
                .map(|(path, text)| PackageSource::new(path, text))
                .collect::<Vec<_>>();
            let files = kept
                .iter()
                .map(|(path, file)| (*path, file))
                .chain(
                    added
                        .iter()
                        .filter(|_| tree == 1)
                        .map(|(path, file)| (*path, file)),
                )
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_values()
                .collect::<Vec<_>>();
            project_with_metadata(&files, &metadata, revision, previous)
        };
        let first = build(0, 1, None);
        let edited = build(1, 2, Some(&first));
        let reverted = build(0, 3, Some(&edited));
        for (warm, cold, step) in [
            (&edited, build(1, 2, None), "edited"),
            (&reverted, build(0, 3, None), "reverted"),
        ] {
            assert_eq!(
                warm.graph().records(),
                cold.graph().records(),
                "{name}, {step}"
            );
            assert_same_uses(warm, &cold);
            assert_eq!(
                static_outputs(warm),
                static_outputs(&cold),
                "{name}, {step}"
            );
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            let recomputed = replay.recomputed_rust;
            assert!(
                recomputed <= edit.recomputed_max,
                "{name}, {step}: {recomputed} files resolved again"
            );
            let late = replay.recomputed_rust_late;
            assert!(
                late <= edit.recomputed_max,
                "{name}, {step}: the late passes of {late} files ran again"
            );
        }
    }
}

/// A member takes a dependency over from its workspace. An edit of the workspace resolves the
/// file that names the dependency again, and no file when it states one that nobody names.
#[test]
fn a_workspace_dependency_edit_equals_a_cold_build_and_resolves_only_who_asked() {
    const WORKSPACES: [(&str, Option<&str>, usize); 5] = [
        ("[workspace]\nmembers = ['app']\n", None, 3),
        (
            "[workspace]\nmembers = ['app']\n[workspace.dependencies]\nunnamed = '1'\n",
            None,
            0,
        ),
        (
            "[workspace]\nmembers = ['app']\n[workspace.dependencies]\nother = '1'\n",
            Some("rift://symbol/rust/other#open"),
            1,
        ),
        (
            "[workspace]\nmembers = ['app']\n[workspace.dependencies]\n\
             other = { package = 'another', version = '1' }\n",
            Some("rift://symbol/rust/another#open"),
            1,
        ),
        ("[workspace]\nmembers = ['app']\n", None, 1),
    ];
    const MEMBER: &str = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
        [dependencies]\nother.workspace = true\n";
    let paths =
        ["Cargo.toml", "app/Cargo.toml"].map(|path| ProjectPath::new(path).expect("manifest path"));
    let files = [
        (
            "app/src/alone.rs",
            "pub fn alone() { inner(); }\nfn inner() {}\n",
        ),
        ("app/src/calls.rs", "pub fn run() { other::open(); }\n"),
        ("app/src/lib.rs", "pub mod alone;\npub mod calls;\n"),
    ]
    .map(|(path, text)| source_file(path, text));
    let files = files.iter().collect::<Vec<_>>();
    let mut previous: Option<WorkspaceSemantics> = None;
    for (revision, (root, target, resolved_max)) in (1..).zip(WORKSPACES) {
        let metadata = [
            PackageSource::new(&paths[0], root),
            PackageSource::new(&paths[1], MEMBER),
        ];
        let warm = project_with_metadata(&files, &metadata, revision, previous.as_ref());
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(warm.graph().records(), cold.graph().records(), "{root}");
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{root}");
        let external = &warm.static_resolution.external;
        let opened = external
            .iter()
            .map(|row| row.target.as_str())
            .find(|target| target.ends_with("#open"));
        assert_eq!(opened, target, "{root}");
        let replay = warm.static_resolution.replay.as_deref().expect("a record");
        let recomputed = replay.recomputed_rust;
        assert!(
            recomputed <= resolved_max,
            "{root}: {recomputed} files resolved again"
        );
        previous = Some(warm);
    }
}

/// An edit of the crate root resolves a module file again only when what the pass reads of
/// its `mod` item changed: its admission, its file or its declaration, not its place.
#[test]
fn an_edit_of_the_crate_root_resolves_the_modules_it_changes() {
    const BEFORE: &str = "pub mod a;\npub mod b;\npub mod macros;\npub mod user;\n\
                          pub fn entry() { a::apart(); }\n";
    // How many files each edit resolves at most, the crate root itself included.
    const EDITS: [(&str, &str, &str, usize); 5] = [
        ("a body", "a::apart();", "a::apart(); b::item();", 1),
        ("a line above", "pub mod a;", "\npub mod a;", 1),
        (
            "macros in scope",
            "pub mod macros;",
            "#[macro_use]\npub mod macros;",
            1,
        ),
        // `src/b.rs` and the caller of its function.
        (
            "a condition",
            "pub mod b;",
            "#[cfg(feature = \"extra\")]\npub mod b;",
            3,
        ),
        // Both files that can be the module, and the caller.
        (
            "another file",
            "pub mod b;",
            "#[path = \"c.rs\"]\npub mod b;",
            4,
        ),
    ];
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let rest = [
        ("src/a.rs", "pub fn apart() {}\n"),
        ("src/b.rs", "pub fn item() {}\n"),
        ("src/c.rs", "pub fn item() { inner(); }\nfn inner() {}\n"),
        ("src/macros.rs", "macro_rules! noted { () => {}; }\n"),
        ("src/user.rs", "pub fn run() { crate::b::item(); }\n"),
    ]
    .map(|(path, text)| source_file(path, text));
    for (name, written, edited, resolved) in EDITS {
        assert!(BEFORE.contains(written), "{name}");
        let roots = [BEFORE.to_owned(), BEFORE.replacen(written, edited, 1)]
            .map(|text| source_file(APP_LIB.0, &text));
        let build = |root: &IndexedFile, revision, previous: Option<&WorkspaceSemantics>| {
            let [a, b, c, macros, user] = &rest;
            project_with_metadata(
                &[a, b, c, root, macros, user],
                &metadata,
                revision,
                previous,
            )
        };
        let first = build(&roots[0], 1, None);
        let warm = build(&roots[1], 2, Some(&first));
        let reverted = build(&roots[0], 3, Some(&warm));
        for (warm, cold) in [
            (&warm, build(&roots[1], 2, None)),
            (&reverted, build(&roots[0], 3, None)),
        ] {
            assert_eq!(warm.graph().records(), cold.graph().records(), "{name}");
            assert_same_uses(warm, &cold);
            assert_eq!(static_outputs(warm), static_outputs(&cold), "{name}");
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            let counts = (replay.recomputed_rust, replay.reused_rust);
            assert!(counts.0 <= resolved, "{name}: {counts:?}");
            assert_eq!(counts.0 + counts.1, 6, "{name}");
            let late = replay.recomputed_rust_late;
            assert!(
                late <= resolved,
                "{name}: the late passes of {late} files ran again"
            );
        }
    }
}

/// How many modules lie right below the root of [`module_tree`].
const TREE_MODULES: usize = 24;

/// A crate whose every file names the root and other modules: by `crate::`, by
/// `pub(crate)`, by `super` and as the parent of its items. No file but the root names an
/// item declared there.
fn module_tree() -> Vec<(String, String)> {
    let root = (0..TREE_MODULES)
        .map(|number| format!("pub mod part{number:02};\n"))
        .chain(["pub fn entry() {\n    part00::go();\n}\n".to_owned()])
        .chain(["pub mod last;\n".to_owned()])
        .collect::<String>();
    let mut files = vec![
        ("src/last.rs".to_owned(), "pub fn go() {}\n".to_owned()),
        (APP_LIB.0.to_owned(), root),
    ];
    for number in 0..TREE_MODULES {
        let next = (number + 1) % TREE_MODULES;
        files.push((
            format!("src/part{number:02}.rs"),
            format!(
                "pub mod inner;\nuse crate::part{next:02}::Held as Next;\npub(crate) struct Held;\n\
                 pub(crate) fn go() {{ crate::part{next:02}::inner::reach(); }}\n\
                 pub fn give(_: Next) {{ super::last::go(); }}\n"
            ),
        ));
        files.push((
            format!("src/part{number:02}/inner.rs"),
            "pub(crate) fn reach() { super::go(); crate::last::go(); }\n".to_owned(),
        ));
    }
    files.sort();
    files
}

/// Every file of a crate names its root. An edit there that changes no declaration the
/// other files name moves the root and the modules below the edit, and resolves the root
/// alone. The rows of the other files state the present places like a build from nothing.
#[test]
fn an_edit_of_a_crate_root_resolves_the_root_alone() {
    // Each edit of the root: its name, the text it replaces and the text it puts there.
    const EDITS: [(&str, &str, &str); 4] = [
        (
            "a longer body",
            "part00::go();",
            "part00::go();\n    part01::go();",
        ),
        ("an empty body", "    part00::go();\n", ""),
        (
            "a line above",
            "pub mod part00;",
            "//! The crate.\npub mod part00;",
        ),
        (
            "a function more",
            "pub fn entry",
            "fn apart() {}\npub fn entry",
        ),
    ];
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let texts = module_tree();
    let written = texts
        .iter()
        .map(|(path, text)| source_file(path, text))
        .collect::<Vec<_>>();
    let at = texts
        .iter()
        .position(|(path, _)| path == APP_LIB.0)
        .expect("a root");
    for (name, before, after) in EDITS {
        assert!(texts[at].1.contains(before), "{name}");
        let root = source_file(APP_LIB.0, &texts[at].1.replacen(before, after, 1));
        let build = |is_edited: bool, revision, previous: Option<&WorkspaceSemantics>| {
            let mut files = written.iter().collect::<Vec<_>>();
            if is_edited {
                files[at] = &root;
            }
            project_with_metadata(&files, &metadata, revision, previous)
        };
        let first = build(false, 1, None);
        let edited = build(true, 2, Some(&first));
        // Without a change the rows that took the new places are read once more.
        let repeated = build(true, 3, Some(&edited));
        let reverted = build(false, 4, Some(&repeated));
        for (warm, cold, resolved, step) in [
            (&edited, build(true, 2, None), 1, "edited"),
            (&repeated, build(true, 3, None), 0, "repeated"),
            (&reverted, build(false, 4, None), 1, "reverted"),
        ] {
            assert_eq!(
                warm.graph().records(),
                cold.graph().records(),
                "{name}, {step}"
            );
            assert_same_uses(warm, &cold);
            assert_eq!(
                static_outputs(warm),
                static_outputs(&cold),
                "{name}, {step}"
            );
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            let counts = (replay.recomputed_rust, replay.recomputed_rust_late);
            assert!(
                counts.0 <= resolved && counts.1 <= resolved,
                "{name}, {step}: {counts:?} files ran again"
            );
        }
    }
}

/// A module the other files of [`imported_module`] name in every way a step reads another
/// file: by functions, a method with its return, a constructor, a field, a trait with its
/// implementation, a constant, an alias and a parameter that takes a closure.
const IMPORTED: &str = "use crate::kinds::Kind;\n\
    pub const LIMIT: u8 = 1;\n\
    pub fn above() -> Held {\n    let kind = Kind::new();\n    Held { kind }\n}\n\
    pub struct Held { pub kind: Kind }\n\
    impl Held {\n    pub fn kind(&self) -> &Kind {\n        &self.kind\n    }\n}\n\
    pub trait Named { fn name(&self) -> u8; }\n\
    impl Named for Held {\n    fn name(&self) -> u8 {\n        LIMIT\n    }\n}\n\
    pub type Alias = Held;\n\
    pub fn with<T, F: Fn(&T) -> u8>(value: T, run: F) -> u8 {\n    run(&value)\n}\n\
    pub fn below() -> u8 {\n    2\n}\n";

/// The text of `src/kinds.rs`, where a method returns `returned`.
fn imported_kinds(returned: &str) -> String {
    format!(
        "pub struct Kind;\npub struct Other;\nimpl Kind {{\n    pub fn new() -> Self {{ Kind }}\n    \
         pub fn next(&self) -> {returned} {{ todo!() }}\n    pub fn leaf(&self) {{}}\n}}\n\
         impl Other {{\n    pub fn leaf(&self) {{}}\n}}\n"
    )
}

/// `src/api.rs` with `api` as its text, `src/kinds.rs` whose method returns `returned`, the
/// files that name the module, and one that names nothing of it.
fn imported_module(api: &str, returned: &str) -> Vec<IndexedFile> {
    let kinds = imported_kinds(returned);
    [
        (
            "src/alone.rs",
            "pub fn alone() { inner(); }\nfn inner() {}\n",
        ),
        ("src/api.rs", api),
        (
            "src/calls.rs",
            "use crate::api::{self, above, Named};\n\
             pub fn run() -> u8 {\n    above().kind().next().leaf();\n    \
             above().name() + api::below() + api::LIMIT\n}\n",
        ),
        (
            "src/closures.rs",
            "use crate::api::{with, Alias, Held};\n\
             pub fn run(held: Held) -> u8 {\n    \
             with(held, |held| { held.kind().leaf(); 1 })\n}\n\
             pub fn read(held: &Alias) { held.kind.leaf(); }\n",
        ),
        ("src/kinds.rs", kinds.as_str()),
        (
            APP_LIB.0,
            "pub mod alone;\npub mod api;\npub mod calls;\npub mod closures;\n\
             pub mod kinds;\npub mod shared;\npub use api::below;\n",
        ),
        (
            "src/shared.rs",
            "pub use crate::api::*;\npub fn run() -> u8 { crate::below() + below() }\n",
        ),
    ]
    .iter()
    .map(|(path, text)| source_file(path, text))
    .collect()
}

/// Edits of a body in the module: their names, the text they replace and the text they put
/// there. They stand above, between and below the declarations the other files name.
const IMPORTED_EDITS: [(&str, &str, &str); 5] = [
    (
        "the first body",
        "    let kind = Kind::new();\n",
        "    below();\n    let kind = Kind::new();\n",
    ),
    (
        "a method",
        "        &self.kind\n",
        "        self.name();\n        &self.kind\n",
    ),
    (
        "a trait method",
        "        LIMIT\n",
        "        below() + LIMIT\n",
    ),
    ("the last body", "    2\n", "    LIMIT\n"),
    ("the same length", "    2\n", "    3\n"),
];

/// A pass over another file reads of the module what lies outside its function bodies. An
/// edit of a body therefore runs none of them again, and the uses the others have
/// of a declaration below the edit state its present place.
#[test]
fn a_body_edit_of_an_imported_file_keeps_its_readers() {
    body_edits_keep_the_readers(IMPORTED, &IMPORTED_EDITS);
}

/// The grammar lacks `safe`, and a module with a parse error had all its readers run again
/// after every edit.
#[test]
fn a_body_edit_of_a_file_with_safe_foreign_functions_keeps_its_readers() {
    let text = format!("{IMPORTED}unsafe extern \"C\" {{\n    pub safe fn outside();\n}}\n");
    body_edits_keep_the_readers(&text, &IMPORTED_EDITS[..2]);
}

/// The module keeps its parse error through every edit.
#[test]
fn a_body_edit_of_a_file_with_a_parse_error_keeps_its_readers() {
    let text = imported_with_a_parse_error();
    assert!(source_file("src/api.rs", &text).syntax().has_errors());
    body_edits_keep_the_readers(&text, &IMPORTED_EDITS[..2]);
}

/// The module with a parse error below everything the other files name.
fn imported_with_a_parse_error() -> String {
    format!("{IMPORTED}pub fn found() {{\n    let = ;\n}}\n")
}

/// Three steps ask what an edit changed. Beside a parse error the answer parses both whole
/// texts again, so the steps share one. The third edit goes back to a version that was
/// compared with another one before.
#[test]
fn edits_beside_a_parse_error_compare_the_whole_texts_once_each() {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let [(_, first, first_edited), (_, second, second_edited), ..] = IMPORTED_EDITS;
    let text = imported_with_a_parse_error();
    let edited = text.replacen(first, first_edited, 1);
    let edited_twice = edited.replacen(second, second_edited, 1);
    assert!(edited != text && edited_twice != edited);

    let others = imported_module(&text, "Other");
    let versions = [text, edited, edited_twice].map(|text| source_file("src/api.rs", &text));
    let files = |at: usize| {
        let api = &versions[at];
        others
            .iter()
            .map(|file| if file.path() == api.path() { api } else { file })
            .collect::<Vec<_>>()
    };
    let mut held = project_with_metadata(&files(0), &metadata, 1, None);
    for (at, revision) in [(1, 2), (2, 3), (1, 4)] {
        let now = versions[at].syntax();
        assert!(now.has_errors(), "step {revision}");
        let before = compared_bodies(now);
        let warm = project_with_metadata(&files(at), &metadata, revision, Some(&held));
        assert_eq!(compared_bodies(now) - before, 1, "step {revision}");
        let cold = project_with_metadata(&files(at), &metadata, revision, None);
        assert_eq!(warm.graph().records(), cold.graph().records());
        assert_eq!(warm.graph().edges(), cold.graph().edges());
        assert_eq!(static_outputs(&warm), static_outputs(&cold));
        assert_same_uses(&warm, &cold);
        held = warm;
    }
}

/// An implementation in a function body gives its type a method in every file. Beside a parse
/// error in that body an edit can break the method or make it whole again. After each edit the
/// reader finds what it finds in a build from nothing, in the main tree and in a worktree.
#[test]
fn a_method_that_breaks_in_an_edited_body_equals_a_cold_build() {
    const HELD: &str = "pub struct Held;\npub fn run() {\n    impl Held {\n        \
                        pub fn act(&self) {}\n        pub fn more(&self) {}\n    }\n    \
                        let = ;\n}\n";
    const EDITS: [(&str, &str); 4] = [
        ("act(&self) {}", "act(&self {}"),
        ("act(&self) {}", "act(&self) { let = ; }"),
        ("pub fn act", "pub pub fn act"),
        ("let = ;", "let = ; ;"),
    ];
    const USER: &str = "src/user.rs";
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let calls = "pub fn call(held: &crate::held::Held) {\n    held.act();\n    held.more();\n}\n";
    let whole = [
        source_file("src/held.rs", HELD),
        source_file(APP_LIB.0, "pub mod held;\npub mod user;\n"),
        source_file(USER, calls),
    ];
    let whole_files = whole.iter().collect::<Vec<_>>();
    let base = project_with_metadata(&whole_files, &metadata, 1, None);
    let base_tree = whole.iter();
    let base_tree = base_tree.map(|file| (file.path().as_str().to_owned(), file.clone()));
    let base_tree = base_tree.collect::<Tree>();
    for (at, (written, edited)) in EDITS.into_iter().enumerate() {
        let broken = source_file("src/held.rs", &HELD.replacen(written, edited, 1));
        assert!(whole[0].syntax().has_errors() && broken.syntax().has_errors());
        let broken_files = [&broken, &whole[1], &whole[2]];
        let mut main = project_with_metadata(&whole_files, &metadata, 1, None);
        let mut earlier: Option<OverlaidProject> = None;
        for (is_broken, revision) in [true, false, true].into_iter().zip(2..) {
            let step = format!("{edited}, step {revision}");
            let files = if is_broken {
                broken_files.to_vec()
            } else {
                whole_files.clone()
            };
            let cold = project_with_metadata(&files, &metadata, revision, None);
            let warm = project_with_metadata(&files, &metadata, revision, Some(&main));
            assert_eq!(warm.graph().records(), cold.graph().records(), "{step}");
            assert_eq!(warm.graph().edges(), cold.graph().edges(), "{step}");
            assert_same_uses(&warm, &cold);
            assert_eq!(static_outputs(&warm), static_outputs(&cold), "{step}");
            // The first edit takes the end of the parameters, and the method with it.
            if at == 0 {
                let (found, held) = (targets_used_in(&cold, USER), targets_used_in(&base, USER));
                assert_eq!(found != held, is_broken, "{step}");
            }
            main = warm;

            let tree = files.iter();
            let tree = tree.map(|file| (file.path().as_str().to_owned(), (*file).clone()));
            let changed = differing_files(&tree.collect(), &base_tree);
            let follows = (&base, earlier.as_ref());
            let built =
                OverlaidProject::whole(&files, &metadata, revision, follows, (&changed, None));
            let compared = (files.as_slice(), &changed);
            earlier = Some(compared_with_cold(built, compared, (&base, &cold), &step));
        }
    }
}

/// Makes each of the `edits` in the module `imported`, takes it back, and changes a third
/// file in between.
fn body_edits_keep_the_readers(imported: &str, edits: &[(&str, &str, &str)]) {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let before = imported_module(imported, "Other");
    let returning = imported_module(imported, "Kind");
    for (name, written, edited) in edits {
        assert!(imported.contains(written), "{name}");
        let text = imported.replacen(written, edited, 1);
        let after = imported_module(&text, "Other");
        // The files that stay keep their facts from step to step.
        let tree = |is_edited: bool, returns_kind: bool| {
            let api = if is_edited { &after } else { &before };
            let kinds = if returns_kind { &returning } else { &before };
            let files = before.iter().enumerate();
            files
                .map(|(at, file)| match file.path().as_str() {
                    "src/api.rs" => &api[at],
                    "src/kinds.rs" => &kinds[at],
                    _ => file,
                })
                .collect::<Vec<_>>()
        };
        let mut held = project_with_metadata(&tree(false, false), &metadata, 1, None);
        // The return of a method in a third file changes what the readers of the module
        // name, in the step after an edit they did not run again for.
        for (revision, (is_edited, returns_kind, is_body_edit)) in (2..).zip([
            (true, false, true),
            (true, true, false),
            (false, true, true),
            (false, false, false),
        ]) {
            let files = tree(is_edited, returns_kind);
            let warm = project_with_metadata(&files, &metadata, revision, Some(&held));
            let cold = project_with_metadata(&files, &metadata, revision, None);
            let step = format!("{name}, step {revision}");
            assert_eq!(warm.graph().records(), cold.graph().records(), "{step}");
            assert_eq!(warm.graph().edges(), cold.graph().edges(), "{step}");
            assert_same_uses(&warm, &cold);
            assert_eq!(static_outputs(&warm), static_outputs(&cold), "{step}");
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            // `src/lib.rs` and `src/shared.rs` have aliases of declarations the edit moves,
            // so these run again beside the module.
            if is_body_edit {
                let counts = (replay.recomputed_rust, replay.recomputed_rust_late);
                assert!(
                    counts.0 <= 3 && counts.1 <= 3,
                    "{step}: {counts:?} files ran again"
                );
            }
            held = warm;
        }
    }
}

/// Two modules write the same function and the same trait at the same places. A name both
/// give is ambiguous, wherever the two declarations stand in their files, so an edit above
/// one of them, in a body or beside it, changes no use of the file that asks for the name.
#[test]
fn equal_declarations_of_two_modules_are_two_declarations() {
    const EQUAL: &str = "fn above() {\n    1;\n}\n\
        pub fn item() {}\npub trait Run { fn go(&self); }\n";
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let root = source_file(
        APP_LIB.0,
        "pub mod first;\npub mod second;\npub mod user;\n",
    );
    let user = source_file(
        "src/user.rs",
        "use crate::first::*;\nuse crate::second::*;\npub fn run() { item(); }\n\
         pub fn both<T: crate::first::Run + crate::second::Run>(value: T) { value.go(); }\n",
    );
    let first = source_file("src/first.rs", EQUAL);
    let in_a_body = EQUAL.replacen("    1;\n", "    1;\n    2;\n", 1);
    let beside = format!("// Another place.\n{EQUAL}");
    let seconds = [EQUAL, &in_a_body, &beside].map(|text| source_file("src/second.rs", text));
    let mut held: Option<WorkspaceSemantics> = None;
    for (revision, second) in (1..).zip([0, 1, 0, 2, 0]) {
        let files = [&first, &root, &seconds[second], &user];
        let warm = project_with_metadata(&files, &metadata, revision, held.as_ref());
        let cold = project_with_metadata(&files, &metadata, revision, None);
        for project in [&warm, &cold] {
            let mut rows = project.static_occurrences();
            assert!(
                !rows.any(|row| row.role == rift_core::ReferenceRole::Call),
                "{revision}"
            );
        }
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{revision}");
        held = Some(warm);
    }
}

/// Edits of the declarations in the module: their names, the text they replace, the text
/// they put there, and how many files resolve again at most, where the edit lies behind
/// everything the other files name.
const DECLARED_EDITS: [(&str, &str, &str, Option<usize>); 13] = [
    // The module, the two files with an alias or a glob of it that others see, and the one
    // that names the function through a glob before it is there.
    (
        "a new function",
        "    2\n}\n",
        "    2\n}\npub fn fresh() {}\n",
        Some(4),
    ),
    // The first three, and the file that calls the function.
    (
        "a longer signature",
        "pub fn below()",
        "pub fn below(more: u8)",
        Some(4),
    ),
    (
        "a new use",
        "use crate::kinds::Kind;\n",
        "use crate::kinds::Kind;\nuse crate::alone::alone;\n",
        None,
    ),
    (
        "a use of another type",
        "use crate::kinds::Kind;\n",
        "use crate::kinds::Other as Kind;\n",
        None,
    ),
    (
        "a new module",
        "pub const LIMIT",
        "pub mod nested { pub fn fresh() {} }\npub const LIMIT",
        None,
    ),
    (
        "a new method",
        "        &self.kind\n    }\n",
        "        &self.kind\n    }\n    pub fn name(&self) -> Kind { todo!() }\n",
        None,
    ),
    (
        "another return",
        "pub fn above() -> Held",
        "pub fn above() -> Kind",
        None,
    ),
    (
        "a function less",
        "pub fn below() -> u8 {\n    2\n}\n",
        "",
        None,
    ),
    (
        "a second function of a name",
        "    2\n}\n",
        "    2\n}\npub fn above() {}\n",
        None,
    ),
    ("a private constant", "pub const LIMIT", "const LIMIT", None),
    (
        "a configured function",
        "pub fn below()",
        "#[cfg(feature = \"none\")]\npub fn below()",
        None,
    ),
    (
        "another implementation header",
        "impl Named for Held",
        "impl Named for Alias",
        None,
    ),
    ("another bound", "F: Fn(&T)", "F: Fn(u8, &T)", None),
];

/// The files of [`imported_module`] with one more, which takes every name of the module and
/// calls a function that is there after an edit only.
fn globbed_module(api: &str, returned: &str) -> Vec<IndexedFile> {
    let mut files = imported_module(api, returned);
    files.push(source_file(
        "src/globbed.rs",
        "use crate::api::*;\npub fn run() {\n    fresh();\n    above().kind().leaf();\n}\n",
    ));
    for file in &mut files {
        if file.path().as_str() == APP_LIB.0 {
            *file = source_file(
                APP_LIB.0,
                "pub mod alone;\npub mod api;\npub mod calls;\npub mod closures;\n\
                 pub mod globbed;\npub mod kinds;\npub mod shared;\npub use api::below;\n",
            );
        }
    }
    files.sort_by_key(|file| file.path().clone());
    files
}

/// A step over another file lists the declarations of the module it read and the names it
/// looked up, found or not. An edit of a declaration runs those again that read it or get
/// another answer, and the uses equal those of a build from nothing.
#[test]
fn an_edit_of_an_imported_declaration_reaches_what_reads_it() {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let before = globbed_module(IMPORTED, "Other");
    let returning = globbed_module(IMPORTED, "Kind");
    for (name, written, edited, resolved_max) in DECLARED_EDITS {
        assert!(IMPORTED.contains(written), "{name}");
        let after = globbed_module(&IMPORTED.replacen(written, edited, 1), "Other");
        let tree = |is_edited: bool, returns_kind: bool| {
            let api = if is_edited { &after } else { &before };
            let kinds = if returns_kind { &returning } else { &before };
            let files = before.iter().enumerate();
            files
                .map(|(at, file)| match file.path().as_str() {
                    "src/api.rs" => &api[at],
                    "src/kinds.rs" => &kinds[at],
                    _ => file,
                })
                .collect::<Vec<_>>()
        };
        let mut held = project_with_metadata(&tree(false, false), &metadata, 1, None);
        for (revision, (is_edited, returns_kind, is_of_module)) in (2..).zip([
            (true, false, true),
            (true, true, false),
            (false, true, true),
            // Both files at once.
            (true, false, false),
            (false, false, true),
        ]) {
            let files = tree(is_edited, returns_kind);
            let warm = project_with_metadata(&files, &metadata, revision, Some(&held));
            let cold = project_with_metadata(&files, &metadata, revision, None);
            let step = format!("{name}, step {revision}");
            assert_eq!(warm.graph().records(), cold.graph().records(), "{step}");
            assert_eq!(warm.graph().edges(), cold.graph().edges(), "{step}");
            assert_same_uses(&warm, &cold);
            assert_eq!(static_outputs(&warm), static_outputs(&cold), "{step}");
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            if let Some(resolved_max) = resolved_max.filter(|_| is_of_module) {
                let resolved = replay.recomputed_rust;
                assert!(
                    resolved <= resolved_max,
                    "{step}: {resolved} files ran again"
                );
            }
            held = warm;
        }
    }
}

/// The same in a worktree, one edit after the other over one base.
#[test]
fn an_edit_of_an_imported_declaration_in_an_overlay_reaches_what_reads_it() {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let before = globbed_module(IMPORTED, "Other");
    let files = before.iter().collect::<Vec<_>>();
    let base = project_with_metadata(&files, &metadata, 1, None);
    let api = ProjectPath::new("src/api.rs").expect("source path");
    let is_api = |file: &&IndexedFile| *file.path() == api;
    let at = files.iter().position(is_api).expect("the module");
    let changed = std::collections::BTreeSet::from([api]);
    let mut earlier: Option<OverlaidProject> = None;
    for (revision, (name, written, edited, _)) in (2..).zip(DECLARED_EDITS) {
        let after = source_file("src/api.rs", &IMPORTED.replacen(written, edited, 1));
        let mut files = files.clone();
        files[at] = &after;
        let follows = (&base, earlier.as_ref());
        let warm = OverlaidProject::build(&files, &metadata, revision, follows, &changed);
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(warm.uses(&base), sorted_uses(cold.static_uses()), "{name}");
        earlier = Some(warm);
    }
}

/// A module many files call. Above the function they call another one comes, grows and
/// goes. Below it the type it returns comes, becomes another one and goes, and the function
/// stays where it is. After each edit the uses equal those of a build from nothing, in the
/// main checkout and in a worktree.
#[test]
fn callers_follow_a_return_type_past_what_moves_around_it() {
    use std::fmt::Write as _;

    const ABOVE: [&str; 4] = [
        "",
        "pub fn above() -> u8 { 1 }\n",
        "pub fn above() -> u8 {\n    let one = 1;\n    one\n}\n",
        "pub fn above(more: crate::kinds::Kind) -> crate::kinds::Kind { more }\n",
    ];
    const BELOW: [&str; 4] = [
        "",
        "use crate::kinds::Kind as T;\n",
        "pub struct T;\nimpl T { pub fn leaf(&self) {} }\n",
        "use crate::kinds::Other as T;\n",
    ];
    /// The text above the function and the one below it.
    const STEPS: [(usize, usize); 14] = [
        (0, 0),
        (1, 0),
        (2, 0),
        (0, 0),
        (0, 1),
        (0, 0),
        (0, 2),
        (0, 3),
        (2, 3),
        (1, 1),
        (1, 0),
        (3, 1),
        (3, 0),
        (0, 1),
    ];
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let callers = (0..12).map(|number| format!("caller{number:02}"));
    let callers = callers.collect::<Vec<_>>();
    let mut root = String::from("pub mod api;\npub mod kinds;\n");
    for caller in &callers {
        writeln!(root, "pub mod {caller};").expect("a string takes text");
    }
    let mut others = vec![
        source_file(APP_LIB.0, &root),
        source_file(
            "src/kinds.rs",
            "pub struct Kind;\nimpl Kind { pub fn leaf(&self) {} }\n\
             pub struct Other;\nimpl Other { pub fn leaf(&self) {} }\n",
        ),
    ];
    others.extend(callers.iter().map(|caller| {
        let text = "pub fn run() { crate::api::make().leaf(); }\n";
        source_file(&format!("src/{caller}.rs"), text)
    }));
    let api = ProjectPath::new("src/api.rs").expect("source path");
    let changed = std::collections::BTreeSet::from([api]);
    let apis = STEPS.map(|(above, below)| {
        let (above, below) = (ABOVE[above], BELOW[below]);
        let text = format!("{above}pub fn make() -> T {{\n    loop {{}}\n}}\n{below}");
        source_file("src/api.rs", &text)
    });
    let tree = |step: usize| {
        let mut files = others.iter().chain([&apis[step]]).collect::<Vec<_>>();
        files.sort_by_key(|file| file.path().clone());
        files
    };
    let base = project_with_metadata(&tree(0), &metadata, 1, None);
    let mut held: Option<WorkspaceSemantics> = None;
    let mut overlaid: Option<OverlaidProject> = None;
    for (revision, step) in (2..).zip(1..STEPS.len()) {
        let files = tree(step);
        let name = format!("step {step}: {:?}", STEPS[step]);
        let previous = held.as_ref().unwrap_or(&base);
        let warm = project_with_metadata(&files, &metadata, revision, Some(previous));
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(warm.graph().records(), cold.graph().records(), "{name}");
        assert_eq!(warm.graph().edges(), cold.graph().edges(), "{name}");
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{name}");
        let reached = cold.static_occurrences();
        let reached = reached.filter(|row| format!("{:?}", row.target).contains("leaf"));
        let is_typed = STEPS[step].1 != 0;
        assert_eq!(reached.count() >= callers.len(), is_typed, "{name}");
        let follows = (&base, overlaid.as_ref());
        let over = OverlaidProject::build(&files, &metadata, revision, follows, &changed);
        assert_eq!(over.uses(&base), sorted_uses(cold.static_uses()), "{name}");
        held = Some(warm);
        overlaid = Some(over);
    }
}

/// A new function above, between and below the functions that many files call. No place
/// makes a caller run again: the types of the callables are asked for by declaration.
#[test]
fn a_new_function_at_any_place_keeps_the_callers() {
    const FIRST: &str = "pub fn first() -> Kind { todo!() }\n";
    const SECOND: &str = "pub fn second() -> Kind { todo!() }\n";
    const NEW: &str = "pub fn fresh() -> u8 { 1 }\n";
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let callers = (0..12).map(|at| format!("use{at:02}"));
    let callers = callers.collect::<Vec<_>>();
    let modules = callers.iter().map(|caller| format!("pub mod {caller};\n"));
    let root = format!(
        "pub mod api;\npub mod kinds;\n{}",
        modules.collect::<String>()
    );
    let mut others = vec![
        source_file(APP_LIB.0, &root),
        source_file(
            "src/kinds.rs",
            "pub struct Kind;\nimpl Kind { pub fn leaf(&self) {} }\n",
        ),
    ];
    others.extend(callers.iter().map(|caller| {
        source_file(
            &format!("src/{caller}.rs"),
            "pub fn run() {\n    crate::api::first().leaf();\n    \
             crate::api::second().leaf();\n}\n",
        )
    }));
    let api = |parts: &[&str]| {
        let text = format!("use crate::kinds::Kind;\n{}", parts.concat());
        source_file("src/api.rs", &text)
    };
    let before = api(&[FIRST, SECOND]);
    let places = [
        ("above", api(&[NEW, FIRST, SECOND])),
        ("between", api(&[FIRST, NEW, SECOND])),
        ("below", api(&[FIRST, SECOND, NEW])),
    ];
    let tree = |api| {
        let mut files = others.iter().chain([api]).collect::<Vec<_>>();
        files.sort_by_key(|file| file.path().clone());
        files
    };
    let base = project_with_metadata(&tree(&before), &metadata, 1, None);
    for (name, after) in &places {
        let added = project_with_metadata(&tree(after), &metadata, 2, Some(&base));
        let removed = project_with_metadata(&tree(&before), &metadata, 3, Some(&added));
        for (warm, files, revision) in [(&added, tree(after), 2), (&removed, tree(&before), 3)] {
            let step = format!("{name}, revision {revision}");
            let cold = project_with_metadata(&files, &metadata, revision, None);
            assert_eq!(warm.graph().records(), cold.graph().records(), "{step}");
            assert_same_uses(warm, &cold);
            assert_eq!(static_outputs(warm), static_outputs(&cold), "{step}");
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            let counts = (replay.recomputed_rust, replay.recomputed_rust_late);
            // The module itself, and the root that declares it.
            assert!(
                counts.0 <= 2 && counts.1 <= 2,
                "{step}: {counts:?} files ran again"
            );
        }
    }
}

/// The headers of two implementations write a type by a name their file imports. A new
/// function in that file keeps the callers, whose written arguments choose between the two.
/// Another `use` item under the same name changes what each header says, and no declaration.
#[test]
fn a_caller_follows_the_names_an_implementation_header_writes() {
    const HEADERS: &str = "pub struct S;\npub trait Make<A> { fn make(&self) -> A; }\n\
        impl Make<T> for S { fn make(&self) -> T { todo!() } }\n\
        impl Make<U> for S { fn make(&self) -> U { todo!() } }\n";
    const NAMES: &str = "use crate::kinds::{T, U};\n";
    const OTHERS: &str = "use crate::kinds::{T as U, U as T};\n";
    const NEW: &str = "pub fn fresh<A>(value: A) -> A { value }\n";
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let callers = (0..12).map(|at| format!("use{at:02}"));
    let callers = callers.collect::<Vec<_>>();
    let modules = callers.iter().map(|caller| format!("pub mod {caller};\n"));
    let root = format!(
        "pub mod api;\npub mod kinds;\n{}",
        modules.collect::<String>()
    );
    let mut others = vec![
        source_file(APP_LIB.0, &root),
        source_file("src/kinds.rs", "pub struct T;\npub struct U;\n"),
    ];
    others.extend(callers.iter().map(|caller| {
        source_file(
            &format!("src/{caller}.rs"),
            "use crate::api::{Make, S};\nuse crate::kinds::{T, U};\n\
             pub fn first(value: S) { <S as Make<T>>::make(&value); }\n\
             pub fn second(value: S) { <S as Make<U>>::make(&value); }\n",
        )
    }));
    let apis = [
        [NAMES, HEADERS, ""],
        [NAMES, NEW, HEADERS],
        [NAMES, HEADERS, NEW],
        [OTHERS, HEADERS, NEW],
        [OTHERS, HEADERS, ""],
    ];
    let apis = apis.map(|parts| source_file("src/api.rs", &parts.concat()));
    let mut held: Option<WorkspaceSemantics> = None;
    // The text of the module, and whether the callers can stay. One edit that takes the
    // function from above the headers to below them holds the headers too.
    let steps = [
        (0, false),
        (1, true),
        (0, true),
        (2, true),
        (1, false),
        (2, false),
        (3, false),
        (4, true),
        (0, false),
    ];
    for (revision, (api, stays)) in (1..).zip(steps) {
        let mut files = others.iter().chain([&apis[api]]).collect::<Vec<_>>();
        files.sort_by_key(|file| file.path().clone());
        let warm = project_with_metadata(&files, &metadata, revision, held.as_ref());
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(warm.graph().records(), cold.graph().records(), "{revision}");
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{revision}");
        let mut reached = cold.static_occurrences();
        assert!(
            reached.any(|row| row.role == rift_core::ReferenceRole::Call),
            "{revision}"
        );
        let replay = warm.static_resolution.replay.as_deref().expect("a record");
        let counts = (replay.recomputed_rust, replay.recomputed_rust_late);
        // The module itself, and the root that declares it.
        assert!(
            !stays || (counts.0 <= 2 && counts.1 <= 2),
            "{revision}: {counts:?} files ran again"
        );
        held = Some(warm);
    }
}

/// An edited declaration in one step with a feature that takes another one out of the file:
/// the files that call the other one change too.
#[test]
fn an_edited_declaration_beside_a_changed_feature_reaches_the_readers() {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let manifests = ["'extra'", ""].map(|default| {
        format!(
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
             [features]\ndefault = [{default}]\nextra = []\n"
        )
    });
    let root = source_file(APP_LIB.0, "pub mod api;\npub mod calls;\n");
    let calls = source_file(
        "src/calls.rs",
        "pub fn run() { crate::api::gated(); crate::api::always(); }\n",
    );
    let apis = ["", "more: u8"].map(|parameters| {
        let text = format!(
            "pub fn first({parameters}) {{}}\n#[cfg(feature = \"extra\")]\npub fn gated() {{}}\n\
             pub fn always() {{}}\n"
        );
        source_file("src/api.rs", &text)
    });
    let mut held: Option<WorkspaceSemantics> = None;
    for (revision, (api, feature)) in (1..).zip([(0, 0), (1, 1), (0, 0), (1, 0), (0, 1)]) {
        let metadata = [PackageSource::new(&manifest, &manifests[feature])];
        let files = [&apis[api], &calls, &root];
        let warm = project_with_metadata(&files, &metadata, revision, held.as_ref());
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{revision}");
        held = Some(warm);
    }
}

/// Files that read both `src/api.rs` and `src/kinds.rs` and claim what they name there in
/// units of the graph.
const CLAIMING: [&str; 3] = ["src/first.rs", "src/second.rs", "src/third.rs"];

/// The files of [`imported_module`] with those of [`CLAIMING`], in the order of their paths.
fn claiming_module() -> Vec<IndexedFile> {
    let more = CLAIMING.map(|path| {
        let text = "use crate::api::{above, below};\nuse crate::kinds::Kind;\n\
             pub fn run() {\n    above().kind().leaf();\n    below();\n    Kind::new().leaf();\n}\n";
        source_file(path, text)
    });
    let root = source_file(
        APP_LIB.0,
        "pub mod alone;\npub mod api;\npub mod calls;\npub mod closures;\npub mod first;\n\
         pub mod kinds;\npub mod second;\npub mod shared;\npub mod third;\npub use api::below;\n",
    );
    let mut files = imported_module(IMPORTED, "Other");
    files.retain(|file| file.path().as_str() != APP_LIB.0);
    files.push(root);
    files.extend(more);
    files.sort_by_key(|file| file.path().clone());
    files
}

/// `src/api.rs` and `src/kinds.rs`, each with an edit of a body above what others name.
fn claimed_edits() -> [IndexedFile; 2] {
    let (_, written, edited) = IMPORTED_EDITS[0];
    let kinds = imported_kinds("Other").replacen("{ Kind }", "{ Self::new(); Kind }", 1);
    [
        source_file("src/api.rs", &IMPORTED.replacen(written, edited, 1)),
        source_file("src/kinds.rs", &kinds),
    ]
}

/// Several files read two edited ones, some of them both, and claim what they named there
/// in units of the graph. After each edit they claim it in the units these files have then.
#[test]
fn body_edits_of_two_files_keep_their_many_readers() {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let before = claiming_module();
    let [api, kinds] = claimed_edits();
    let tree = |is_api_edited: bool, is_kinds_edited: bool| {
        let files = before.iter().map(|file| match file.path().as_str() {
            "src/api.rs" if is_api_edited => &api,
            "src/kinds.rs" if is_kinds_edited => &kinds,
            _ => file,
        });
        files.collect::<Vec<_>>()
    };
    let claims_of = |view: &WorkspaceSemantics| {
        let replay = view.static_resolution.replay.as_deref().expect("a record");
        CLAIMING.map(|path| replay.compacted_positive_reads_for(path))
    };
    let mut held = project_with_metadata(&tree(false, false), &metadata, 1, None);
    let claims = claims_of(&held);
    assert!(claims.iter().all(|claims| *claims > 0), "{claims:?}");
    for (revision, (is_api_edited, is_kinds_edited)) in (2..).zip([
        (true, false),
        (false, false),
        (true, true),
        (false, true),
        (true, false),
        (false, false),
    ]) {
        let files = tree(is_api_edited, is_kinds_edited);
        let warm = project_with_metadata(&files, &metadata, revision, Some(&held));
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(warm.graph().records(), cold.graph().records());
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{revision}");
        assert_eq!(claims_of(&warm), claims, "step {revision}");
        let replay = warm.static_resolution.replay.as_deref().expect("a record");
        // The edited files, and the two with aliases of declarations the edits move.
        let counts = (replay.recomputed_rust, replay.recomputed_rust_late);
        assert!(
            counts.0 <= 4 && counts.1 <= 4,
            "step {revision}: {counts:?} files ran again"
        );
        held = warm;
    }
}

/// A body edit in one step with a feature that takes a function out of the edited file:
/// the files that call it change too.
#[test]
fn a_body_edit_beside_a_changed_feature_reaches_the_readers() {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let features = |default: &str| {
        format!(
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
             [features]\ndefault = [{default}]\nextra = []\n"
        )
    };
    let manifests = [features("'extra'"), features("")];
    let root = source_file(APP_LIB.0, "pub mod api;\npub mod calls;\n");
    let calls = source_file(
        "src/calls.rs",
        "pub fn run() { crate::api::gated(); crate::api::always(); }\n",
    );
    let apis = ["", " always(); "].map(|body| {
        let text = format!(
            "pub fn first() {{{body}}}\n#[cfg(feature = \"extra\")]\npub fn gated() {{}}\n\
             pub fn always() {{}}\n"
        );
        source_file("src/api.rs", &text)
    });
    let mut held: Option<WorkspaceSemantics> = None;
    for (revision, (body, feature)) in (1..).zip([(0, 0), (1, 1), (0, 0), (1, 0), (0, 1)]) {
        let metadata = [PackageSource::new(&manifest, &manifests[feature])];
        let files = [&apis[body], &calls, &root];
        let warm = project_with_metadata(&files, &metadata, revision, held.as_ref());
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{revision}");
        held = Some(warm);
    }
}

/// Edits in functions around and beside local implementations, while another file calls
/// functions of the same names.
#[test]
fn edits_beside_local_implementations_reach_what_a_new_build_reaches() {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let root = source_file(APP_LIB.0, "pub mod api;\npub mod calls;\n");
    let calls = source_file(
        "src/calls.rs",
        "use crate::api::Held;\npub fn run(held: Held) { held.part(); held.make(); held.free(); }\n",
    );
    let api = |inside: &str, outside: &str| {
        let text = format!(
            "pub struct Held;\nconst _: () = {{\n    impl Held {{\n        \
             pub fn part(&self) {{{inside}}}\n    }}\n}};\n\
             pub fn make() {{\n    struct Local;\n    impl Local {{ fn held(&self) {{}} }}\n\
             {outside}}}\nimpl Held {{ pub fn free() {{}} }}\n"
        );
        source_file("src/api.rs", &text)
    };
    let steps = [
        api("", ""),
        api(" make(); ", ""),
        api(" make(); ", "    Local.held();\n"),
        api("", "    Local.held();\n    Local.held();\n"),
    ];
    let mut held: Option<WorkspaceSemantics> = None;
    for (revision, step) in (1..).zip(&steps) {
        let files = [step, &calls, &root];
        let warm = project_with_metadata(&files, &metadata, revision, held.as_ref());
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{revision}");
        held = Some(warm);
    }
}

/// The same in a worktree, whose edited file has no unit to claim there.
#[test]
fn a_body_edit_of_an_imported_file_in_an_overlay_keeps_its_readers() {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let before = imported_module(IMPORTED, "Other");
    let files = before.iter().collect::<Vec<_>>();
    let base = project_with_metadata(&files, &metadata, 1, None);
    let api = ProjectPath::new("src/api.rs").expect("source path");
    let at = files
        .iter()
        .position(|file| *file.path() == api)
        .expect("the module");
    let changed = std::collections::BTreeSet::from([api]);
    let mut earlier: Option<OverlaidProject> = None;
    for (revision, (name, written, edited)) in (2..).zip(IMPORTED_EDITS) {
        let after = source_file("src/api.rs", &IMPORTED.replacen(written, edited, 1));
        let mut files = files.clone();
        files[at] = &after;
        let follows = (&base, earlier.as_ref());
        let warm = OverlaidProject::build(&files, &metadata, revision, follows, &changed);
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(warm.uses(&base), sorted_uses(cold.static_uses()), "{name}");
        // Only the first build of the overlay is one body edit away from the one before it.
        if earlier.is_none() {
            let (first, late) = warm.resolved();
            assert!(first <= 3 && late <= 3, "{name}: {first}, {late}");
        }
        earlier = Some(warm);
    }
}

/// The first edit of a file comes after a build of the overlay that changed another one. The
/// readers claimed what they name in units of the base, and no build of the overlay states
/// units of its own, so the claims are opened there.
#[test]
fn a_body_edit_after_a_build_of_the_overlay_keeps_the_claiming_readers() {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let before = claiming_module();
    let base = project_with_metadata(&before.iter().collect::<Vec<_>>(), &metadata, 1, None);
    let replay = base.static_resolution.replay.as_deref().expect("a record");
    let claims = CLAIMING.map(|path| replay.compacted_positive_reads_for(path));
    assert!(claims.iter().all(|claims| *claims > 0), "{claims:?}");
    let alone = source_file(
        "src/alone.rs",
        "pub fn alone() { inner(); inner(); }\nfn inner() {}\n",
    );
    let [api, kinds] = claimed_edits();
    let mut files = before.iter().collect::<Vec<_>>();
    let mut changed = std::collections::BTreeSet::new();
    let mut earlier: Option<OverlaidProject> = None;
    for (revision, edited) in (2..).zip([&alone, &api, &kinds]) {
        let path = edited.path();
        let at = files.iter().position(|file| file.path() == path);
        files[at.expect("a file of the tree")] = edited;
        changed.insert(path.clone());
        let follows = (&base, earlier.as_ref());
        let warm = OverlaidProject::build(&files, &metadata, revision, follows, &changed);
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(warm.uses(&base), sorted_uses(cold.static_uses()), "{path}");
        // The edited file, and those with aliases of declarations the edit moves.
        let (first, late) = warm.resolved();
        assert!(first <= 4 && late <= 4, "{path}: {first}, {late}");
        earlier = Some(warm);
    }
}

/// Two edits in a row of a body above what `src/calls.rs` and `src/closures.rs` name in the
/// module, then in a worktree. Both files are kept, and their rows state the present places.
#[test]
fn kept_readers_of_a_module_state_the_present_place_of_each_target() {
    const MODULE: &str = "src/api.rs";
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let (_, written, _) = IMPORTED_EDITS[0];
    let texts = [0, 1, 2].map(|calls| {
        let body = format!("{}{written}", "    below();\n".repeat(calls));
        IMPORTED.replacen(written, &body, 1)
    });
    let edited = [&texts[1], &texts[2]].map(|text| source_file(MODULE, text));
    let before = imported_module(IMPORTED, "Other");
    let module = before
        .iter()
        .position(|file| file.path().as_str() == MODULE);
    let module = module.expect("the module");
    let at = IMPORTED.find(written).expect("the body");
    let base = project_with_metadata(&before.iter().collect::<Vec<_>>(), &metadata, 1, None);
    let changed = std::collections::BTreeSet::from([ProjectPath::new(MODULE).expect("path")]);
    let mut held: Option<WorkspaceSemantics> = None;
    let mut earlier: Option<OverlaidProject> = None;
    for (step, after) in edited.iter().enumerate() {
        let mut files = before.iter().collect::<Vec<_>>();
        files[module] = after;
        let revision = u64::try_from(step).expect("a small step") + 2;
        let last = held.as_ref().unwrap_or(&base);
        let warm = project_with_metadata(&files, &metadata, revision, Some(last));
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_same_uses(&warm, &cold);
        assert_eq!(static_outputs(&warm), static_outputs(&cold), "{step}");
        let lengths = (texts[step].len(), texts[step + 1].len());
        for path in ["src/calls.rs", "src/closures.rs"] {
            let places = places_in(last, path, MODULE);
            assert!(!places.is_empty(), "{path}");
            let expected = behind_edit(places, at, lengths);
            assert_eq!(places_in(&warm, path, MODULE), expected, "{path}, {step}");
        }
        let replay = warm.static_resolution.replay.as_deref().expect("a record");
        // The module, and the two files with aliases of declarations the edit moves.
        let counts = (replay.recomputed_rust, replay.recomputed_rust_late);
        assert!(counts.0 <= 3 && counts.1 <= 3, "{step}: {counts:?}");
        let follows = (&base, earlier.as_ref());
        let overlay = OverlaidProject::build(&files, &metadata, revision, follows, &changed);
        assert_eq!(
            overlay.uses(&base),
            sorted_uses(cold.static_uses()),
            "{step}"
        );
        let (first, late) = overlay.resolved();
        assert!(first <= 3 && late <= 3, "{step}: {first}, {late}");
        (held, earlier) = (Some(warm), Some(overlay));
    }
}

/// An implementation in a function body gives its type methods in every file. An edit there
/// can change what one returns while every declaration stays.
#[test]
fn an_edit_of_an_implementation_in_a_body_reaches_the_other_files() {
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let root = source_file(APP_LIB.0, "pub mod api;\npub mod calls;\n");
    let calls = source_file(
        "src/calls.rs",
        "use crate::api::Held;\npub fn run(held: Held) { held.part().leaf(); }\n",
    );
    let api = |returned: &str| {
        let text = format!(
            "pub struct Held;\npub struct Aa;\npub struct Bb;\n\
             impl Aa {{ pub fn leaf(&self) {{}} }}\nimpl Bb {{ pub fn leaf(&self) {{}} }}\n\
             pub fn outer() {{\n    impl Held {{ pub fn part(&self) -> {returned} {{ todo!() }} }}\n}}\n"
        );
        source_file("src/api.rs", &text)
    };
    let (one, other) = (api("Aa"), api("Bb"));
    let first = project_with_metadata(&[&one, &calls, &root], &metadata, 1, None);
    let files = [&other, &calls, &root];
    let warm = project_with_metadata(&files, &metadata, 2, Some(&first));
    let cold = project_with_metadata(&files, &metadata, 2, None);
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_same_uses(&warm, &cold);
    assert_eq!(static_outputs(&warm), static_outputs(&cold));
}

/// One publication of an overlay, with the files that read from it and not from its base.
struct OverlaidProject {
    semantics: WorkspaceSemantics,
    answered: std::collections::BTreeSet<ProjectPath>,
}

impl OverlaidProject {
    /// Resolves `files` as the tree of an overlay of `base` whose own files are `changed`,
    /// after the `earlier` build of the overlay.
    fn build(
        files: &[&IndexedFile],
        metadata: &[PackageSource<'_>],
        revision: u64,
        (base, earlier): (&WorkspaceSemantics, Option<&Self>),
        changed: &std::collections::BTreeSet<ProjectPath>,
    ) -> Self {
        let follows = (base, earlier);
        let built = Self::whole(files, metadata, revision, follows, (changed, None));
        Self::answering(built, files, base, changed)
    }

    /// The build of the whole tree, whose recorded passes may take `room` bytes.
    fn whole(
        files: &[&IndexedFile],
        metadata: &[PackageSource<'_>],
        revision: u64,
        (base, earlier): (&WorkspaceSemantics, Option<&Self>),
        (changed, room): (&std::collections::BTreeSet<ProjectPath>, Option<usize>),
    ) -> WorkspaceSemantics {
        let overlaid = OverlaidResolution {
            base,
            earlier: earlier.map(|earlier| &earlier.semantics),
        };
        let followed = Followed {
            previous: Some(base),
            prepared: None,
            overlaid: Some((overlaid, changed)),
            room,
        };
        project_following(files, metadata, revision, followed)
    }

    /// What the overlay keeps of `built`: the files it answers for.
    fn answering(
        built: WorkspaceSemantics,
        files: &[&IndexedFile],
        base: &WorkspaceSemantics,
        changed: &std::collections::BTreeSet<ProjectPath>,
    ) -> Self {
        // An overlay answers for a file with another place than in its base too.
        let place = |view: &WorkspaceSemantics, path: &ProjectPath| {
            let source = view.captured_sources.files.get(path)?;
            let modules = &view.captured_sources.resolved_modules;
            let module = modules.get(source.placement.unit()).cloned();
            Some((Arc::clone(&source.placement), module))
        };
        let mut answered = built.files_stating_other_uses(base);
        answered.extend(changed.iter().cloned());
        answered.extend(
            files
                .iter()
                .map(|file| file.path())
                .filter(|path| place(&built, path) != place(base, path))
                .cloned(),
        );
        Self {
            semantics: built.answering(&answered, base),
            answered,
        }
    }

    /// Every use of the tree, each file read from the publication that answers for it.
    fn uses(&self, base: &WorkspaceSemantics) -> Vec<String> {
        let hidden = |unit: &rift_core::SourceUnitId| self.hides(unit);
        let layers = self.semantics.layered_static_uses(base, &hidden);
        sorted_uses(layers.map(|(_, used)| used))
    }

    /// The owner of every use of the tree, each named by the publication that states the use.
    fn owners(&self, base: &WorkspaceSemantics) -> Vec<String> {
        use rift_provider::RowLayer;

        let hidden = |unit: &rift_core::SourceUnitId| self.hides(unit);
        let layers = self.semantics.layered_static_uses(base, &hidden);
        sorted_owners(layers.map(|(layer, used)| match layer {
            RowLayer::Overlay => (&self.semantics, used),
            RowLayer::Base => (base, used),
        }))
    }

    /// The module of every file of the tree, each read from the publication that answers
    /// for the file.
    fn modules(
        &self,
        base: &WorkspaceSemantics,
    ) -> std::collections::BTreeMap<rift_core::SourceUnitId, rift_protocol::identity::SymbolAddress>
    {
        let mut modules = base.modules.clone();
        modules.retain(|unit, _| !self.hides(unit));
        modules.extend(self.semantics.modules.clone());
        modules
    }

    /// Read over `base`, the overlay states the uses, their owners and the modules that a
    /// build of the tree from nothing states.
    fn assert_states_the_tree(&self, base: &WorkspaceSemantics, fresh: &Stated, step: &str) {
        assert_eq!(self.uses(base), fresh.uses, "{step}");
        assert_eq!(self.owners(base), fresh.owners, "{step}");
        assert_eq!(self.modules(base), fresh.modules, "{step}");
    }

    /// Whether the overlay answers for the file `unit`, and not its base.
    fn hides(&self, unit: &rift_core::SourceUnitId) -> bool {
        ProjectPath::new(unit.key().as_str()).is_ok_and(|path| self.answered.contains(&path))
    }

    /// Whether this build took over the imports of the Rust files.
    fn takes_rust_imports(&self) -> bool {
        let replay = self.semantics.static_replay().expect("a record");
        replay.rust_import_steps() == 0
    }

    /// How many Rust files this build resolved again, by their earlier and their late passes.
    fn resolved(&self) -> (usize, usize) {
        let replay = self.semantics.static_replay().expect("a record");
        (replay.recomputed_rust, replay.recomputed_rust_late)
    }
}

/// What a build from nothing states of its tree. None of it names the revision of the build:
/// an overlay states the same with the rows of an earlier base.
struct Stated {
    uses: Vec<String>,
    owners: Vec<String>,
    modules:
        std::collections::BTreeMap<rift_core::SourceUnitId, rift_protocol::identity::SymbolAddress>,
}

impl Stated {
    fn by(fresh: &WorkspaceSemantics) -> Self {
        Self {
            uses: sorted_uses(fresh.static_uses()),
            owners: sorted_owners(fresh.static_uses().map(|used| (fresh, used))),
            modules: fresh.modules.clone(),
        }
    }
}

/// What the rows of `path` name in the file at `module`: each target with the start and the
/// end of its declaration there.
fn places_in(
    view: &WorkspaceSemantics,
    path: &str,
    module: &str,
) -> std::collections::BTreeSet<(String, u64, u64)> {
    let uses = view.static_occurrences();
    uses.filter(|used| used.binding.unit().key().as_str() == path)
        .filter_map(|used| Some((&used.target, used.target_binding.as_ref()?)))
        .filter(|(_, binding)| binding.unit().key().as_str() == module)
        .map(|(target, binding)| {
            let range = binding.range();
            (format!("{target:?}"), range.start(), range.end())
        })
        .collect()
}

/// The base has no rows for these callers. One keeps its full pass, the
/// other only its questions. Growing the first function moves the second
/// without changing what either caller imports.
fn check_settled_caller(extension: &str, library: &str, calls: &str) {
    let page = source_file("page.py", "def page():\n    return 0\n");
    let base = project_with_metadata(&[&page], &[], 1, None);
    let path = format!("lib.{extension}");
    let client = format!("client.{extension}");
    let before = local_file(&path, library);
    let after = local_file(&path, &library.replacen('1', "100000", 1));
    let caller = local_file(&client, calls);
    let other = local_file(
        &format!("other.{extension}"),
        &calls.replace("call", "another"),
    );
    let mut files = [&before, &caller, &other];
    let changed = files.iter().map(|file| file.path().clone()).collect();
    let mut prior = OverlaidProject::build(&files, &[], 2, (&base, None), &changed);
    let clean = project_with_metadata(&files, &[], 2, None);
    prior.assert_states_the_tree(&base, &Stated::by(&clean), "initial calls");
    let first = places_in(&clean, &client, &path);
    assert!(!first.is_empty());
    let record = prior
        .semantics
        .static_resolution
        .replay
        .as_mut()
        .expect("replay");
    Arc::get_mut(record)
        .expect("one publication")
        .saturate_without(&client);

    files[0] = &after;
    let warm = OverlaidProject::build(&files, &[], 3, (&base, Some(&prior)), &changed);
    let cold = project_with_metadata(&files, &[], 3, None);
    let moved = places_in(&cold, &client, &path);
    assert_ne!(first, moved);
    assert_eq!(places_in(&warm.semantics, &client, &path), moved);
    warm.assert_states_the_tree(&base, &Stated::by(&cold), "moved imports, reads and calls");
}

fn check_settled_module(extension: &str) {
    check_settled_caller(
        extension,
        "function pad() { console.log(1); }\nexport function read() { return 1; }\n",
        "import {read} from './lib.js'; export function call() { return read(); }",
    );
}

#[test]
fn a_settled_javascript_caller_follows_a_moved_declaration() {
    check_settled_module("js");
}

#[test]
fn a_settled_typescript_caller_follows_a_moved_declaration() {
    check_settled_module("ts");
}

#[test]
fn a_settled_python_caller_follows_a_moved_declaration() {
    check_settled_caller(
        "py",
        "def pad():\n    print(1)\n\ndef read():\n    return 1\n",
        "from lib import read\n\ndef call():\n    return read()\n",
    );
}

/// These `places` after an edit at the byte `at` that gives a file of the first length the
/// second one.
fn behind_edit(
    places: std::collections::BTreeSet<(String, u64, u64)>,
    at: usize,
    (before, after): (usize, usize),
) -> std::collections::BTreeSet<(String, u64, u64)> {
    let [at, before, after] =
        [at, before, after].map(|count| u64::try_from(count).expect("a short text"));
    let now = |place: u64| {
        if place > at {
            place + after - before
        } else {
            place
        }
    };
    let places = places.into_iter();
    places
        .map(|(target, start, end)| (target, now(start), now(end)))
        .collect()
}

/// The owner of each use, with where the use stands.
fn sorted_owners<'a>(
    uses: impl Iterator<Item = (&'a WorkspaceSemantics, crate::StaticUse<'a>)>,
) -> Vec<String> {
    let rows = uses.map(|(view, used)| format!("{:?} {:?}", used.source, view.use_owner(&used)));
    let mut rows = rows.collect::<Vec<_>>();
    rows.sort();
    rows
}

fn sorted_uses<'a>(uses: impl Iterator<Item = crate::StaticUse<'a>>) -> Vec<String> {
    let mut rows = uses.map(|used| format!("{used:?}")).collect::<Vec<_>>();
    rows.sort();
    rows
}

/// The builds of an overlay follow each other over one base, and over the next base when it
/// moves. The files read from the overlay and from the base state together what a build from
/// nothing does.
///
/// `tables` lists the texts each file can have, `manifests` those of the manifest.
fn assert_a_chain_over_a_base_equals_cold_builds(
    tables: &[(&str, &[Option<&str>])],
    manifests: (&str, &[&str]),
) {
    assert_a_chain_beside_a_package_equals_cold_builds(tables, manifests, None);
}

/// The same with the path and the text of the manifest of another package, which stays.
fn assert_a_chain_beside_a_package_equals_cold_builds(
    tables: &[(&str, &[Option<&str>])],
    (manifest, manifests): (&str, &[&str]),
    beside: Option<(&ProjectPath, &str)>,
) {
    let manifest = ProjectPath::new(manifest).expect("manifest path");
    // Every text is parsed once: a file keeps its facts while the overlay holds it.
    let parsed = tables
        .iter()
        .map(|(path, texts)| {
            let files = texts.iter().map(|text| Some(source_file(path, (*text)?)));
            files.collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    // The text of each file by its place in the table, and that of the manifest behind them.
    let paths = tables.iter().map(|(path, _)| *path);
    let paths = paths.chain([manifest.as_str()]).collect::<Vec<_>>();
    let counts = tables.iter().map(|(_, texts)| texts.len());
    let mut chosen = vec![0_usize; paths.len()];
    let steps = overlay_steps(
        counts.chain([manifests.len()]).collect(),
        tables
            .iter()
            .map(|(_, texts)| texts.iter().position(Option::is_none)),
    );
    let tree = |chosen: &[usize]| {
        let files = parsed.iter().zip(chosen);
        files
            .filter_map(|(texts, &at)| texts[at].as_ref())
            .collect::<Vec<_>>()
    };
    let metadata = |chosen: &[usize]| {
        let beside = beside.map(|(path, text)| PackageSource::new(path, text));
        let varied = PackageSource::new(&manifest, manifests[chosen[tables.len()]]);
        std::iter::once(varied).chain(beside).collect::<Vec<_>>()
    };
    let cold = |chosen: &[usize], revision| {
        project_with_metadata(&tree(chosen), &metadata(chosen), revision, None)
    };
    let mut base_chosen = chosen.clone();
    let mut base = cold(&chosen, 1);
    let mut earlier: Option<OverlaidProject> = None;
    // A tree the chain comes back to is built from nothing again only to be the next base.
    let mut known = std::collections::BTreeMap::from([(chosen.clone(), Stated::by(&base))]);
    let mut stated = known[&chosen].uses.clone();
    let mut changed_answers = 0_usize;
    for (revision, (made, moves_base)) in (2..).zip(steps) {
        for &(file, to) in &made {
            chosen[file] = to;
        }
        let changed = paths
            .iter()
            .zip(chosen.iter().zip(&base_chosen))
            .filter(|(_, (now, before))| now != before)
            .map(|(path, _)| ProjectPath::new(*path).expect("a path"))
            .collect::<std::collections::BTreeSet<_>>();
        let follows = (&base, earlier.as_ref());
        let metadata = metadata(&chosen);
        let warm = OverlaidProject::build(&tree(&chosen), &metadata, revision, follows, &changed);
        let is_new = !known.contains_key(&chosen);
        let fresh = (is_new || moves_base).then(|| cold(&chosen, revision));
        if let Some(fresh) = &fresh {
            known.insert(chosen.clone(), Stated::by(fresh));
        }
        let expected = &known[&chosen];
        let step = format!("revision {revision}: {}", Edits::named(&made, &paths));
        warm.assert_states_the_tree(&base, expected, &step);
        changed_answers += usize::from(expected.uses != stated);
        stated.clone_from(&expected.uses);
        if let Some(fresh) = fresh.filter(|_| moves_base) {
            // The overlay keeps its last build, which lies over the base it had.
            base = fresh;
            base_chosen.clone_from(&chosen);
        }
        earlier = Some(warm);
    }
    assert!(changed_answers > 0, "no edit changed an answer");
}

#[test]
fn a_chain_of_rust_edits_over_a_base_equals_a_cold_build_at_every_step() {
    assert_a_chain_over_a_base_equals_cold_builds(MODULE_FILES, ("Cargo.toml", MODULE_MANIFESTS));
}

#[test]
fn a_chain_of_python_and_typescript_edits_over_a_base_equals_a_cold_build_at_every_step() {
    const FILES: &[(&str, &[Option<&str>])] = &[
        (
            "app/__init__.py",
            &[Some(""), Some("from app.a import callee\n")],
        ),
        (
            "app/a.py",
            &[
                Some("def callee():\n    return 1\n"),
                Some("LIMIT = 1\n\ndef callee():\n    return LIMIT\n"),
                Some(
                    "class Holder:\n    def value(self):\n        return 1\n\n\
                     def callee():\n    return Holder().value()\n",
                ),
                None,
            ],
        ),
        (
            "app/b.py",
            &[
                Some("from app.a import callee\n\ndef caller():\n    return callee()\n"),
                Some("import app.a\n\ndef caller():\n    return app.a.callee()\n"),
                Some("from app import callee\n\ndef caller():\n    return callee()\n"),
            ],
        ),
        (
            "app/c.py",
            &[
                Some("from app.b import caller\n\ndef last():\n    return caller()\n"),
                None,
            ],
        ),
        (
            "web/a.ts",
            &[
                Some("export function callee(): number { return 1; }\n"),
                Some("const limit = 1;\nexport function callee(): number { return limit; }\n"),
                Some("export const callee = () => 1;\n"),
                None,
            ],
        ),
        (
            "web/b.ts",
            &[
                Some("export * from './a';\n"),
                Some("import { callee } from './a';\nexport { callee };\ncallee();\n"),
                Some("export function callee(): number { return 2; }\n"),
            ],
        ),
        (
            "web/c.ts",
            &[
                Some(
                    "import { callee } from './b';\nexport function last() { return callee(); }\n",
                ),
                Some("import * as b from './b';\nexport function last() { return b.callee(); }\n"),
            ],
        ),
    ];
    const MANIFESTS: &[&str] = &[
        "{\"name\": \"web\", \"version\": \"1.0.0\"}\n",
        "{\"name\": \"web\", \"version\": \"1.0.0\", \"type\": \"module\"}\n",
    ];
    assert_a_chain_over_a_base_equals_cold_builds(FILES, ("package.json", MANIFESTS));
}

/// On a branch where every module right below the root differs from the base, an edit
/// resolves the edited file and those that name it, not the files of the branch.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one ordered sequence of edits of one branch, each compared with its cold build"
)]
fn an_edit_on_a_wide_branch_resolves_the_edited_file_and_who_names_it() {
    const CALL: &str = "crate::part01::inner::reach();";
    // The edited file, the root that declares and calls it, the module that uses it, and
    // the one below it.
    const NAMING: usize = 4;
    const VERSION: &str = "[package]\nname = 'app'\nversion = '0.2.0'\nedition = '2021'\n";
    let manifest_path = ProjectPath::new(APP.0).expect("manifest path");
    let of_base = module_tree();
    let own = |path: &str, text: &str| match path.strip_prefix("src/part") {
        Some(rest) if !rest.contains('/') => format!("{text}fn own() {{ crate::last::go(); }}\n"),
        _ => text.to_owned(),
    };
    let parse = |(path, text): &(String, String)| source_file(path, text);
    let project = |files: &[IndexedFile], manifest: &str, revision| {
        let metadata = [PackageSource::new(&manifest_path, manifest)];
        project_with_metadata(&files.iter().collect::<Vec<_>>(), &metadata, revision, None)
    };
    let of_branch = of_base
        .iter()
        .map(|(path, text)| (path.clone(), own(path, text)))
        .collect::<Vec<_>>();
    let mut base_texts = of_base.clone();
    let mut base_files = of_base.iter().map(parse).collect::<Vec<_>>();
    let mut base = project(&base_files, APP.1, 1);
    let mut texts = of_branch.clone();
    // The branch holds the files it shares with the base as the base parsed them.
    let mut files = of_branch
        .iter()
        .zip(of_base.iter().zip(&base_files))
        .map(|(now, (before, held))| {
            if now == before {
                held.clone()
            } else {
                parse(now)
            }
        })
        .collect::<Vec<_>>();
    let mut manifest = APP.1;
    let mut earlier: Option<OverlaidProject> = None;
    let at = |path: &str| of_base.iter().position(|(held, _)| held == path);
    let edited = |path: &str, change: &dyn Fn(&str) -> String| {
        let at = at(path).expect("a module file");
        (at, change(&of_branch[at].1))
    };
    let body = edited("src/part00.rs", &|text| {
        assert!(text.contains(CALL));
        text.replacen(CALL, &format!("{CALL} {CALL}"), 1)
    });
    let declaration = edited("src/part05.rs", &|text| {
        format!("{text}pub(crate) fn more() {{}}\n")
    });
    let taken_back = {
        let at = at("src/part10.rs").expect("a module file");
        (at, of_base[at].1.clone())
    };
    let after_the_move = edited("src/part15.rs", &|text| format!("//! Moved.\n{text}"));
    // Each step: its name, the edited file, the manifest, whether the base takes the tree
    // of the step before it first, and how many files at most are resolved again.
    let steps = [
        ("the first build", None, None, false, None),
        ("a body", Some(body), None, false, Some(NAMING)),
        (
            "a declaration",
            Some(declaration),
            None,
            false,
            Some(NAMING),
        ),
        ("a manifest", None, Some(VERSION), false, Some(0)),
        ("no edit", None, None, false, Some(0)),
        (
            "the text of the base",
            Some(taken_back),
            None,
            false,
            Some(NAMING),
        ),
        // The passes recorded over the other base prove nothing here.
        ("a moved base", None, None, true, None),
        (
            "an edit over it",
            Some(after_the_move),
            None,
            false,
            Some(NAMING),
        ),
    ];
    for ((name, edit, version, moves, resolved_max), revision) in steps.into_iter().zip(2..) {
        if moves {
            // The base takes half of the branch.
            let half = texts.len() / 2;
            base_texts[..half].clone_from_slice(&texts[..half]);
            base_files[..half].clone_from_slice(&files[..half]);
            base = project(&base_files, manifest, revision);
        }
        if let Some((at, text)) = edit {
            files[at] = source_file(&texts[at].0, &text);
            texts[at].1 = text;
        }
        manifest = version.unwrap_or(manifest);
        let changed = texts
            .iter()
            .zip(&base_texts)
            .filter(|(now, before)| now != before)
            .map(|((path, _), _)| ProjectPath::new(path.as_str()).expect("source path"))
            .collect::<std::collections::BTreeSet<_>>();
        let metadata = [PackageSource::new(&manifest_path, manifest)];
        let warm = OverlaidProject::build(
            &files.iter().collect::<Vec<_>>(),
            &metadata,
            revision,
            (&base, earlier.as_ref()),
            &changed,
        );
        let cold = project(&files, manifest, revision);
        assert_eq!(warm.uses(&base), sorted_uses(cold.static_uses()), "{name}");
        let resolved = warm.resolved();
        if let Some(most) = resolved_max {
            assert!(
                resolved.0 <= most && resolved.1 <= most,
                "{name}: {resolved:?} files resolved again"
            );
        } else {
            assert!(resolved.0 >= changed.len(), "{name}: {resolved:?}");
        }
        earlier = Some(warm);
    }
}

/// An edit of a function body in an overlay takes over the imports of the build before it,
/// also when the overlay declares what its base does not.
/// Over another base the first build makes them anew.
#[test]
fn body_edits_over_a_base_take_over_the_imports() {
    let shapes = |body: &str| {
        let text = format!(
            "pub fn first() -> Shape {{\n    {body}\n    Shape {{ size: Size }}\n}}\n\
             pub struct Shape {{ pub size: Size }}\npub struct Size;\n\
             impl Size {{ pub fn grow(&self) -> Size {{ Size }} }}\n"
        );
        local_file("src/shapes.rs", &text)
    };
    let user = |body: &str, more: &str| {
        let text = format!(
            "use crate::shapes::{{first, Shape}};\n\
             pub fn begin() -> Holder {{\n    {body}\n    Holder {{ shape: first() }}\n}}\n\
             pub struct Holder {{ pub shape: Shape }}\n\
             impl Holder {{ pub fn read(&self) {{ self.shape.size.grow(); }} }}\n\
             pub fn run() {{ begin().shape.size.grow(); first().size.grow(); }}\n{more}"
        );
        local_file("src/user.rs", &text)
    };
    let lib = local_file("src/lib.rs", "pub mod shapes;\npub mod user;\n");
    let manifest = ProjectPath::new(APP.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, APP.1)];
    let one = "let one = 1; drop(one);";
    let two = "let two = 2; drop(two);";
    // Each text is parsed once: a file no step edits keeps its facts.
    let shapes = ["", one, two].map(shapes);
    let more = "pub struct More;\n";
    let user = [("", ""), (one, ""), (one, more), (two, more)].map(|(body, more)| user(body, more));
    // The texts of each step, and whether it takes the tables over.
    let steps = [
        (&shapes[1], &user[0], true),
        (&shapes[1], &user[1], true),
        (&shapes[2], &user[1], true),
        (&shapes[2], &user[2], false),
        (&shapes[1], &user[2], true),
        (&shapes[1], &user[3], true),
    ];
    let (base_shapes, base_user) = (&shapes[0], &user[0]);
    let base = project_with_metadata(&[&lib, base_shapes, base_user], &metadata, 1, None);
    let mut earlier: Option<OverlaidProject> = None;
    for (revision, (shapes, user, kept)) in (2..).zip(steps) {
        let files = [&lib, shapes, user];
        let changed = [(shapes, base_shapes), (user, base_user)]
            .into_iter()
            .filter(|(now, before)| now.source() != before.source())
            .map(|(now, _)| now.path().clone())
            .collect();
        let follows = (&base, earlier.as_ref());
        let warm = OverlaidProject::build(&files, &metadata, revision, follows, &changed);
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(warm.uses(&base), sorted_uses(cold.static_uses()));
        assert_eq!(warm.takes_rust_imports(), kept, "revision {revision}");
        earlier = Some(warm);
    }

    let (shapes, user, _) = steps[steps.len() - 1];
    let files = [&lib, shapes, user];
    let base = project_with_metadata(&[&lib, shapes, base_user], &metadata, 20, None);
    let changed = [user.path().clone()].into();
    let follows = (&base, earlier.as_ref());
    let warm = OverlaidProject::build(&files, &metadata, 21, follows, &changed);
    let cold = project_with_metadata(&files, &metadata, 21, None);
    assert_eq!(warm.uses(&base), sorted_uses(cold.static_uses()));
    assert!(!warm.takes_rust_imports(), "another base");
}

/// An edit of files whose uses the late Rust passes state.
struct LateEdit {
    name: &'static str,
    /// The files as they are after the edit; one the tree lacks is new.
    changed: &'static [(&'static str, &'static str)],
    /// The late passes of how many files run again at most.
    late_max: usize,
}

/// `src/shared.rs` is a module of `src/lib.rs` and of `src/main.rs`, `tests/common/mod.rs`
/// one of both tests. Each names an item of the crate that declares it. `src/alone.rs`
/// names nothing outside itself.
const LATE_FILES: &[(&str, &str)] = &[
    (
        "src/alone.rs",
        "pub fn alone() { inner(); }\nfn inner() {}\n",
    ),
    (
        "src/lib.rs",
        "pub mod alone;\npub mod outer;\npub mod shared;\npub fn ready() {}\n",
    ),
    (
        "src/main.rs",
        "mod shared;\nfn main() { shared::go(); }\nfn ready() {}\n",
    ),
    (
        "src/outer.rs",
        "use crate::shared::Thing;\npub(crate) struct Holder(pub Thing);\n\
         pub fn back() { super::ready(); }\n",
    ),
    (
        "src/shared.rs",
        "pub struct Thing;\npub fn go() { super::ready(); }\n",
    ),
    (
        "tests/common/mod.rs",
        "pub fn go() { super::ready(); inner(); }\nfn inner() {}\n",
    ),
    (
        "tests/first.rs",
        "mod common;\nfn runs() { common::go(); }\nfn ready() {}\n",
    ),
    (
        "tests/second.rs",
        "mod common;\nfn runs() { common::go(); }\nfn ready() {}\n",
    ),
];

const LATE_EDITS: &[LateEdit] = &[
    LateEdit {
        name: "a body nothing else reads",
        changed: &[(
            "src/alone.rs",
            "pub fn alone() { inner(); inner(); }\nfn inner() {}\n",
        )],
        late_max: 1,
    },
    // The item the shared module names moves in one of its two crates.
    LateEdit {
        name: "a body in the second test",
        changed: &[(
            "tests/second.rs",
            "mod common;\nfn runs() { common::go(); common::go(); }\nfn ready() {}\n",
        )],
        late_max: 3,
    },
    LateEdit {
        name: "a removed item of the second test",
        changed: &[(
            "tests/second.rs",
            "mod common;\nfn runs() { common::go(); }\n",
        )],
        late_max: 3,
    },
    LateEdit {
        name: "a body in the binary",
        changed: &[(
            "src/main.rs",
            "mod shared;\nfn main() { shared::go(); shared::go(); }\nfn ready() {}\n",
        )],
        late_max: 5,
    },
    LateEdit {
        name: "the binary no longer declares the module",
        changed: &[("src/main.rs", "fn main() {}\nfn ready() {}\n")],
        late_max: 5,
    },
    // The root and the files that name `ready`, which moves.
    LateEdit {
        name: "an item more in the library root",
        changed: &[(
            "src/lib.rs",
            "pub mod alone;\npub mod outer;\npub mod shared;\npub fn first() {}\n\
             pub fn ready() {}\n",
        )],
        late_max: 3,
    },
    // A library that precedes the selected one takes its place.
    LateEdit {
        name: "an earlier library",
        changed: &[
            (
                "inner/src/lib.rs",
                "pub mod part;\npub fn ready() { crate::part::go(); }\n",
            ),
            ("inner/src/part.rs", "pub fn go() { super::ready(); }\n"),
        ],
        late_max: 10,
    },
];

/// The late passes of a file run again only after an edit of something they asked for, and
/// their rows equal those of a build from nothing, also where two crates compile a file.
#[test]
fn a_late_rust_pass_runs_again_only_for_who_asked() {
    let paths =
        ["Cargo.toml", "inner/Cargo.toml"].map(|path| ProjectPath::new(path).expect("a path"));
    let metadata = [
        PackageSource::new(
            &paths[0],
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        PackageSource::new(
            &paths[1],
            "[package]\nname = 'inner'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
    ];
    let kept = LATE_FILES
        .iter()
        .map(|&(path, text)| (path, source_file(path, text)))
        .collect::<std::collections::BTreeMap<_, _>>();
    for edit in LATE_EDITS {
        let name = edit.name;
        let changed = edit
            .changed
            .iter()
            .map(|&(path, text)| (path, source_file(path, text)))
            .collect::<Vec<_>>();
        let build = |is_edited: bool, revision, previous: Option<&WorkspaceSemantics>| {
            let edited = changed.iter().filter(|_| is_edited);
            let files = kept
                .iter()
                .map(|(path, file)| (*path, file))
                .chain(edited.map(|(path, file)| (*path, file)))
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_values()
                .collect::<Vec<_>>();
            project_with_metadata(&files, &metadata, revision, previous)
        };
        let first = build(false, 1, None);
        assert!(
            first.static_resolution.rust_shared_start.is_some(),
            "the second crate states uses of its own"
        );
        let edited = build(true, 2, Some(&first));
        let reverted = build(false, 3, Some(&edited));
        for (warm, cold, step) in [
            (&edited, build(true, 2, None), "edited"),
            (&reverted, build(false, 3, None), "reverted"),
        ] {
            assert_eq!(
                warm.graph().records(),
                cold.graph().records(),
                "{name}, {step}"
            );
            assert_same_uses(warm, &cold);
            assert_eq!(
                static_outputs(warm),
                static_outputs(&cold),
                "{name}, {step}"
            );
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            let late = replay.recomputed_rust_late;
            assert!(
                late <= edit.late_max,
                "{name}, {step}: the late passes of {late} files ran again"
            );
        }
    }
}

/// One edit of a `package.json` or a `tsconfig.json`.
struct PackageEdit {
    name: &'static str,
    path: &'static str,
    /// The text of the file before and after.
    texts: [&'static str; 2],
    /// How many files at most are resolved again.
    recomputed_max: usize,
}

const ROOT_PACKAGE: &str = r##"{"name":"app","workspaces":["packages/*"],
            "imports":{"#plain":"./src/plain.ts"},
            "dependencies":{"zod":"^4","left":"^1","@app/tool":"workspace:*"}}"##;
const TOOL_PACKAGE: &str = r#"{"name":"@app/tool","exports":"./index.ts","main":"./index.ts"}"#;
const PACKAGE_CONFIG: &str = r#"{"compilerOptions":{"module":"esnext"}}"#;

const PACKAGE_FILES: &[(&str, &str)] = &[
    (
        "lib/format.js",
        "const made = require('./made');\nmade.run();\n",
    ),
    ("lib/made.js", "exports.run = function run() {};\n"),
    ("packages/tool/index.ts", "export function tool() {}\n"),
    ("packages/tool/second.ts", "export function tool() {}\n"),
    (
        "src/alias.ts",
        "import { plain } from '#plain';\nexport function alias() { plain(); }\n",
    ),
    (
        "src/calls.ts",
        "import { plain } from './plain';\nexport function run() { plain(); }\n",
    ),
    (
        "src/external.ts",
        "import { z } from 'zod';\nexport function read() { z.string(); }\n",
    ),
    (
        "src/folder.ts",
        "import { tool } from '../packages/tool';\nexport function folder() { tool(); }\n",
    ),
    (
        "src/member.ts",
        "import { tool } from '@app/tool';\nexport function member() { tool(); }\n",
    ),
    (
        "src/other.ts",
        "import { pad } from 'left';\nexport function other() { pad(); }\n",
    ),
    ("src/plain.ts", "export function plain() {}\n"),
];

const PACKAGE_EDITS: &[PackageEdit] = &[
    PackageEdit {
        name: "the version and the scripts",
        path: "package.json",
        texts: [
            ROOT_PACKAGE,
            r##"{"name":"app","version":"2.0.0","scripts":{"build":"tsc"},"workspaces":["packages/*"],
            "imports":{"#plain":"./src/plain.ts"},
            "dependencies":{"zod":"^4","left":"^2","@app/tool":"workspace:*"}}"##,
        ],
        recomputed_max: 0,
    },
    PackageEdit {
        name: "the name",
        path: "package.json",
        texts: [
            ROOT_PACKAGE,
            r##"{"name":"renamed","workspaces":["packages/*"],
            "imports":{"#plain":"./src/plain.ts"},
            "dependencies":{"zod":"^4","left":"^1","@app/tool":"workspace:*"}}"##,
        ],
        recomputed_max: 0,
    },
    // The two JavaScript files. The extension decides the format of the others.
    PackageEdit {
        name: "the module format",
        path: "package.json",
        texts: [
            ROOT_PACKAGE,
            r##"{"name":"app","type":"module","workspaces":["packages/*"],
            "imports":{"#plain":"./src/plain.ts"},
            "dependencies":{"zod":"^4","left":"^1","@app/tool":"workspace:*"}}"##,
        ],
        recomputed_max: 2,
    },
    PackageEdit {
        name: "a dependency no file names",
        path: "package.json",
        texts: [
            ROOT_PACKAGE,
            r##"{"name":"app","workspaces":["packages/*"],
            "imports":{"#plain":"./src/plain.ts"},
            "dependencies":{"zod":"^4","left":"^1","new":"^1","@app/tool":"workspace:*"}}"##,
        ],
        recomputed_max: 0,
    },
    // The file that names it.
    PackageEdit {
        name: "a removed dependency",
        path: "package.json",
        texts: [
            ROOT_PACKAGE,
            r##"{"name":"app","workspaces":["packages/*"],
            "imports":{"#plain":"./src/plain.ts"},
            "dependencies":{"zod":"^4","@app/tool":"workspace:*"}}"##,
        ],
        recomputed_max: 1,
    },
    PackageEdit {
        name: "an alias of a dependency",
        path: "package.json",
        texts: [
            ROOT_PACKAGE,
            r##"{"name":"app","workspaces":["packages/*"],
            "imports":{"#plain":"./src/plain.ts"},
            "dependencies":{"zod":"npm:zod-next@^4","left":"^1","@app/tool":"workspace:*"}}"##,
        ],
        recomputed_max: 1,
    },
    PackageEdit {
        name: "another target of a private import",
        path: "package.json",
        texts: [
            ROOT_PACKAGE,
            r##"{"name":"app","workspaces":["packages/*"],
            "imports":{"#plain":"./src/other.ts"},
            "dependencies":{"zod":"^4","left":"^1","@app/tool":"workspace:*"}}"##,
        ],
        recomputed_max: 1,
    },
    PackageEdit {
        name: "no workspaces",
        path: "package.json",
        texts: [
            ROOT_PACKAGE,
            r##"{"name":"app",
            "imports":{"#plain":"./src/plain.ts"},
            "dependencies":{"zod":"^4","left":"^1","@app/tool":"workspace:*"}}"##,
        ],
        recomputed_max: 1,
    },
    // The file that names the package, and the one that names its folder.
    PackageEdit {
        name: "the entry of a workspace package",
        path: "packages/tool/package.json",
        texts: [
            TOOL_PACKAGE,
            r#"{"name":"@app/tool","exports":"./second.ts","main":"./second.ts"}"#,
        ],
        recomputed_max: 2,
    },
    PackageEdit {
        name: "the name of a workspace package",
        path: "packages/tool/package.json",
        texts: [
            TOOL_PACKAGE,
            r#"{"name":"@app/kit","exports":"./index.ts","main":"./index.ts"}"#,
        ],
        recomputed_max: 1,
    },
    PackageEdit {
        name: "compiler options that load no module otherwise",
        path: "tsconfig.json",
        texts: [
            PACKAGE_CONFIG,
            r#"{"compilerOptions":{"module":"es2022","strict":true,"paths":{"~/*":["./src/*"]}}}"#,
        ],
        recomputed_max: 0,
    },
];

/// Files that name more of the workspace package than its entry, beside [`PACKAGE_FILES`].
const PACKAGE_USERS: &[(&str, &str)] = &[
    (
        "packages/tool/own.ts",
        "import { tool as own } from '#own';\nimport { tool } from '@app/tool';\nexport function both() { own(); tool(); }\n",
    ),
    (
        "src/near.ts",
        "import { tool } from '@app/tool/near';\nexport function near() { tool(); }\n",
    ),
];

const PACKAGE_USER_EDITS: &[PackageEdit] = &[
    PackageEdit {
        name: "an exported path of a workspace package",
        path: "packages/tool/package.json",
        texts: [
            TOOL_PACKAGE,
            r#"{"name":"@app/tool","exports":{".":"./index.ts","./near":"./second.ts"},"main":"./index.ts"}"#,
        ],
        recomputed_max: 1,
    },
    PackageEdit {
        name: "a private import of a workspace package",
        path: "packages/tool/package.json",
        texts: [
            TOOL_PACKAGE,
            r##"{"name":"@app/tool","exports":"./index.ts","main":"./index.ts","imports":{"#own":"./second.ts"}}"##,
        ],
        recomputed_max: 1,
    },
    // The three files that name the package, and the one that names its folder.
    PackageEdit {
        name: "the types of a workspace package without exports",
        path: "packages/tool/package.json",
        texts: [
            TOOL_PACKAGE,
            r#"{"name":"@app/tool","types":"./second.ts","main":"./index.ts"}"#,
        ],
        recomputed_max: 4,
    },
];

/// After an edit of a package manifest or of the compiler options only the files that asked
/// for what it changes are resolved again, and the result equals a build from nothing.
#[test]
fn a_package_edit_equals_a_cold_build_and_resolves_only_who_asked() {
    assert_package_edits(&[], PACKAGE_EDITS);
    assert_package_edits(PACKAGE_USERS, PACKAGE_USER_EDITS);
}

fn assert_package_edits(users: &[(&str, &str)], edits: &[PackageEdit]) {
    let kept = PACKAGE_FILES
        .iter()
        .chain(users)
        .map(|&(path, text)| source_file(path, text))
        .collect::<Vec<_>>();
    let files = kept.iter().collect::<Vec<_>>();
    let manifests = [
        ("package.json", ROOT_PACKAGE),
        ("packages/tool/package.json", TOOL_PACKAGE),
        ("tsconfig.json", PACKAGE_CONFIG),
    ]
    .map(|(path, text)| (ProjectPath::new(path).expect("manifest path"), text));
    for edit in edits {
        let name = edit.name;
        let build = |tree: usize, revision, previous: Option<&WorkspaceSemantics>| {
            let metadata = manifests
                .iter()
                .map(|(path, text)| {
                    let edited = path.as_str() == edit.path;
                    PackageSource::new(path, if edited { edit.texts[tree] } else { text })
                })
                .collect::<Vec<_>>();
            project_with_metadata(&files, &metadata, revision, previous)
        };
        let first = build(0, 1, None);
        let edited = build(1, 2, Some(&first));
        let reverted = build(0, 3, Some(&edited));
        for (warm, cold, step) in [
            (&edited, build(1, 2, None), "edited"),
            (&reverted, build(0, 3, None), "reverted"),
        ] {
            assert_eq!(
                warm.graph().records(),
                cold.graph().records(),
                "{name}, {step}"
            );
            assert_same_uses(warm, &cold);
            assert_eq!(
                static_outputs(warm),
                static_outputs(&cold),
                "{name}, {step}"
            );
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            let recomputed = files.len() - replay.reused;
            assert!(
                recomputed <= edit.recomputed_max,
                "{name}, {step}: {recomputed} files resolved again"
            );
        }
    }
}

/// The names a file takes from other modules follow an edit of a manifest. An edit of a source
/// file reads no manifest again.
#[test]
fn re_exports_follow_an_edited_manifest_and_a_source_edit_reads_none() {
    let shown = |other: &str| {
        let text = format!(
            "export {{ tool as shown }} from '@app/tool';\n\
             export {{ tool as near }} from '../packages/tool';\n\
             export {{ plain as private }} from '#plain';\n{other}"
        );
        source_file("src/shown.ts", &text)
    };
    let kept = PACKAGE_FILES
        .iter()
        .map(|&(path, text)| source_file(path, text))
        .collect::<Vec<_>>();
    let manifests = [
        ("package.json", ROOT_PACKAGE),
        ("packages/tool/package.json", TOOL_PACKAGE),
        ("tsconfig.json", PACKAGE_CONFIG),
    ]
    .map(|(path, text)| (ProjectPath::new(path).expect("manifest path"), text));
    let build = |shown: &IndexedFile,
                 edit: Option<&PackageEdit>,
                 revision: u64,
                 previous: Option<&WorkspaceSemantics>| {
        let files = kept.iter().chain([shown]).collect::<Vec<_>>();
        let manifests = manifests
            .iter()
            .map(|(path, text)| {
                let edited = edit.filter(|edit| path.as_str() == edit.path);
                let text = edited.map_or(*text, |edit| edit.texts[1]);
                (path, text, crate::test_capture::static_key(text))
            })
            .collect::<Vec<_>>();
        let metadata = manifests
            .iter()
            .map(|(path, text, key)| PackageSource::new(path, text).with_identity(key))
            .collect::<Vec<_>>();
        project_with_metadata(&files, &metadata, revision, previous)
    };
    let aliases = |view: &WorkspaceSemantics, shown: &IndexedFile| {
        view.captured_sources.files[shown.path()]
            .placement
            .aliases()
            .to_vec()
    };
    let before = shown("");
    let first = build(&before, None, 1, None);
    let mut moved = 0;
    for edit in PACKAGE_EDITS {
        let warm = build(&before, Some(edit), 2, Some(&first));
        let cold = build(&before, Some(edit), 2, None);
        assert_eq!(
            aliases(&warm, &before),
            aliases(&cold, &before),
            "{}",
            edit.name
        );
        assert_eq!(
            warm.graph().records(),
            cold.graph().records(),
            "{}",
            edit.name
        );
        moved += usize::from(aliases(&warm, &before) != aliases(&first, &before));
    }
    assert!(moved > 0, "an edit gives a name another target");

    let after = shown("export function own() {}\n");
    crate::static_resolution::MANIFEST_READS.take();
    let warm = build(&after, None, 2, Some(&first));
    assert_eq!(crate::static_resolution::MANIFEST_READS.take(), 0);
    let cold = build(&after, None, 2, None);
    assert_eq!(aliases(&warm, &after), aliases(&cold, &after));
}

/// The private imports of a project hold without a name, a version or an entry in its manifest,
/// as they do when it runs.
#[test]
fn private_imports_hold_in_a_manifest_that_states_nothing_else() {
    let kept = [
        ("src/plain.ts", "export function plain() {}\n"),
        (
            "src/alias.ts",
            "import { plain } from '#plain';\nexport function alias() { plain(); }\n",
        ),
    ]
    .map(|(path, text)| source_file(path, text));
    let path = ProjectPath::new("package.json").expect("manifest path");
    let outputs = |manifest: &str| {
        let files = kept.iter().collect::<Vec<_>>();
        let metadata = [PackageSource::new(&path, manifest)];
        static_outputs(&project_with_metadata(&files, &metadata, 1, None))
    };
    let stated =
        outputs(r##"{"name":"app","version":"1.0.0","imports":{"#plain":"./src/plain.ts"}}"##);
    assert_ne!(stated, outputs(r#"{"name":"app","version":"1.0.0"}"#));
    for manifest in [
        r##"{"name":"app","imports":{"#plain":"./src/plain.ts"}}"##,
        r##"{"version":"1.0.0","imports":{"#plain":"./src/plain.ts"}}"##,
        r##"{"imports":{"#plain":"./src/plain.ts"}}"##,
        r##"{"main":false,"imports":{"#plain":"./src/plain.ts"}}"##,
    ] {
        assert_eq!(outputs(manifest), stated, "{manifest}");
    }
}

/// One edit of a source file. `None` stands for no file.
struct SourceEdit {
    name: &'static str,
    path: &'static str,
    texts: [Option<&'static str>; 2],
    /// How many files at most are resolved again.
    recomputed_max: usize,
}

const LEAF_TEXT: &str = "export function leaf() { return 1; }\nexport function extra() {}\n";
const APART: &str = "export function apart(first) { return first; }\napart(1);\n";
const ALIASED: &str = "function task() {}\nconst first = task;\nconst second = first;\n\
    export function run() { second(); }\n";
const BASE_TYPES: &str = "export interface Base { size: number; }\n";
const PYTHON: &str = "def work():\n    return 1\n";

/// `src/direct.ts` and `src/barrel.ts` name `src/leaf.ts`, `src/through.ts` reaches it by the
/// second. `types/shapes.d.ts` names `types/base.d.ts`. No file names the others.
const SOURCE_FILES: &[(&str, &str)] = &[
    ("lib/aliased.mjs", ALIASED),
    ("src/apart.mjs", APART),
    ("src/barrel.ts", "export { leaf } from './leaf';\n"),
    (
        "src/direct.ts",
        "import { leaf } from './leaf';\nexport function direct(first: number) { leaf(); first; }\n",
    ),
    ("src/leaf.ts", LEAF_TEXT),
    (
        "src/through.ts",
        "import { leaf } from './barrel';\nexport function through() { leaf(); }\n",
    ),
    (
        "src/waits.ts",
        "import { late } from './late';\nexport function waits() { late(); }\n",
    ),
    ("tool.py", PYTHON),
    ("types/base.d.ts", BASE_TYPES),
    (
        "types/shapes.d.ts",
        "export interface Plain { safe: number; }\n\
         export type Earlier = Plain[\"safe\"];\n\
         export interface Routes { one: { response: number }; two: { response: string }; }\n\
         export type Guard<R> = R extends keyof Routes ? Routes[R][\"response\"] : never;\n\
         export type Result<R extends keyof Routes> = Routes[R][\"response\"];\n\
         export type Sized = import('./base').Base;\n",
    ),
];

const SOURCE_EDITS: &[SourceEdit] = &[
    SourceEdit {
        name: "a body no other file reads",
        path: "src/apart.mjs",
        texts: [
            Some(APART),
            Some("export function apart(first) { const next = first; return next; }\napart(1);\n"),
        ],
        recomputed_max: 1,
    },
    SourceEdit {
        name: "a body beside an alias chain",
        path: "lib/aliased.mjs",
        texts: [
            Some(ALIASED),
            Some(
                "function task() { return 2; }\nconst first = task;\nconst second = first;\n\
                 export function run() { second(); }\n",
            ),
        ],
        recomputed_max: 1,
    },
    SourceEdit {
        name: "a file of another language",
        path: "tool.py",
        texts: [
            Some(PYTHON),
            Some("def work():\n    first = 2\n    return first\n"),
        ],
        recomputed_max: 1,
    },
    // The three that reach the file read nothing of the body. The aliases of `src/barrel.ts`
    // hold where the declaration stands, so that file is resolved again too.
    SourceEdit {
        name: "a body of a file others read",
        path: "src/leaf.ts",
        texts: [
            Some(LEAF_TEXT),
            Some("export function leaf() { return 1 + 1; }\nexport function extra() {}\n"),
        ],
        recomputed_max: 2,
    },
    SourceEdit {
        name: "a new export",
        path: "src/leaf.ts",
        texts: [
            Some(LEAF_TEXT),
            Some(
                "export function leaf() { return 1; }\nexport function extra() {}\n\
                 export function more() {}\n",
            ),
        ],
        recomputed_max: 1,
    },
    SourceEdit {
        name: "a removed export",
        path: "src/leaf.ts",
        texts: [
            Some(LEAF_TEXT),
            Some("export function leaf() { return 1; }\n"),
        ],
        recomputed_max: 1,
    },
    SourceEdit {
        name: "a renamed export",
        path: "src/leaf.ts",
        texts: [
            Some(LEAF_TEXT),
            Some("export function branch() { return 1; }\nexport function extra() {}\n"),
        ],
        recomputed_max: 4,
    },
    SourceEdit {
        name: "a new file no other file names",
        path: "src/added.ts",
        texts: [None, Some("export function added() {}\n")],
        recomputed_max: 1,
    },
    // The new file and the one whose import found nothing.
    SourceEdit {
        name: "a new file an import waits for",
        path: "src/late.ts",
        texts: [None, Some("export function late() {}\n")],
        recomputed_max: 2,
    },
    SourceEdit {
        name: "a member of a declaration file",
        path: "types/base.d.ts",
        texts: [
            Some(BASE_TYPES),
            Some("export interface Base { size: number; name: string; }\n"),
        ],
        recomputed_max: 2,
    },
];

/// After an edit of a source file only that file and those that read it are resolved again,
/// with every later stage of their rows, and the result equals a build from nothing.
#[test]
fn a_source_edit_equals_a_cold_build_and_resolves_only_its_readers() {
    let kept = SOURCE_FILES
        .iter()
        .map(|&(path, text)| source_file(path, text))
        .collect::<Vec<_>>();
    for edit in SOURCE_EDITS {
        let name = edit.name;
        let states = edit
            .texts
            .map(|text| text.map(|text| source_file(edit.path, text)));
        let trees = [0, 1].map(|state: usize| {
            let mut files = kept
                .iter()
                .filter(|file| file.path().as_str() != edit.path)
                .chain(&states[state])
                .collect::<Vec<_>>();
            files.sort_unstable_by(|left, right| left.path().cmp(right.path()));
            files
        });
        let first = static_project(&trees[0], 1, None);
        let resolution = &first.static_resolution;
        for (stage, start) in [
            (
                "alias calls",
                resolution.javascript_lexical_alias_call_start,
            ),
            (
                "inline imports",
                resolution.typescript_inline_import_type_start,
            ),
            ("selectors", resolution.typescript_property_selector_start),
            ("keyof members", resolution.typescript_keyof_member_start),
        ] {
            assert!(start.is_some(), "{name}: the files have {stage}");
        }
        let edited = static_project(&trees[1], 2, Some(&first));
        let reverted = static_project(&trees[0], 3, Some(&edited));
        for (warm, state, step) in [(&edited, 1, "edited"), (&reverted, 0, "reverted")] {
            let files = &trees[state];
            let cold = static_project(files, if state == 1 { 2 } else { 3 }, None);
            assert_eq!(
                warm.graph().records(),
                cold.graph().records(),
                "{name}, {step}"
            );
            assert_same_uses(warm, &cold);
            assert_eq!(
                static_outputs(warm),
                static_outputs(&cold),
                "{name}, {step}"
            );
            let replay = warm.static_resolution.replay.as_deref().expect("a record");
            let recomputed = files.len() - replay.reused;
            assert!(
                recomputed <= edit.recomputed_max,
                "{name}, {step}: {recomputed} files resolved again"
            );
        }
    }
}

/// A file that exports another module under a name reads only that module, so an edit of a
/// file it does not name keeps its rows.
#[test]
fn a_module_exported_under_a_name_is_resolved_again_only_after_its_own_edit() {
    let barrel = source_file("index.ts", "export * as jobs from './jobs.js';\n");
    let jobs = source_file("jobs.ts", "export function leaf() { return 1; }\n");
    let other = source_file("other.ts", "export function other() { return 1; }\n");
    let first = static_project(&[&barrel, &jobs, &other], 1, None);
    let edited_other = source_file("other.ts", "export function other() { return 2; }\n");
    let edited_jobs = source_file("jobs.ts", "export function leaf() { return 2; }\n");
    for (files, recomputed_max) in [
        ([&barrel, &jobs, &edited_other], 1),
        ([&barrel, &edited_jobs, &other], 2),
    ] {
        let warm = static_project(&files, 2, Some(&first));
        let cold = static_project(&files, 2, None);
        assert_eq!(warm.graph().records(), cold.graph().records());
        assert_same_uses(&warm, &cold);
        assert!(warm.static_uses().any(|used| {
            used.kind == rift_protocol::read::EdgeKind::Aliases
                && warm
                    .use_owner(&used)
                    .is_some_and(|owner| owner.as_str().ends_with("index#jobs"))
        }));
        let replay = warm.static_resolution.replay.as_deref().expect("a record");
        let recomputed = files.len() - replay.reused;
        assert!(
            recomputed <= recomputed_max,
            "{recomputed} files resolved again"
        );
    }
}

fn graph_aliases(
    view: &WorkspaceSemantics,
) -> impl Iterator<Item = (&SymbolAddress, SymbolAddress)> {
    view.graph().edges().iter().filter_map(|edge| {
        if edge.kind() != rift_core::EdgeKind::Alias {
            return None;
        }
        let owner = view
            .graph()
            .record_for(edge.source().reference())?
            .identity()?;
        let rift_provider::NormalizedTarget::Symbol(target) = edge.target() else {
            return None;
        };
        Some((owner, target.clone()))
    })
}

#[test]
fn shared_syntax_keeps_replay_under_a_new_capture_identity() {
    use rift_protocol::file_identity::{FileIdentity, GitBlobId};
    let original = source_file(
        "main.ts",
        "function leaf() {} export function main() { leaf(); }",
    );
    let first = static_project(&[&original], 7, None);
    let identity = FileIdentity::Blob {
        id: GitBlobId::from_bytes([93; 20]),
        length: u64::try_from(original.source().len()).expect("source length"),
    };
    let captured = IndexedFile::new_with_shared_syntax(
        original.path().clone(),
        Arc::clone(original.source_content()),
        original.file_key().clone(),
        original.executable(),
        Arc::clone(original.syntax_facts()),
    )
    .with_capture_identity(Some(identity));
    let after = static_project(&[&captured], 8, Some(&first));
    assert_same_uses(&after, &first);
    assert!(
        after
            .static_resolution
            .occurrences
            .shares_primary_at(&first.static_resolution.occurrences, "main.ts")
    );
    let bytes = after
        .static_replay_artifact(captured.path())
        .expect("artifact")
        .bytes;
    let start = bytes
        .iter()
        .position(|byte| *byte == b'{')
        .expect("payload");
    let artifact: serde_json::Value = serde_json::from_slice(&bytes[start..]).expect("artifact");
    assert_eq!(
        artifact["source"]["identity"],
        serde_json::to_value(rift_core::FileKey::captured(
            std::path::Path::new("main.ts"),
            identity
        ))
        .expect("identity")
    );
}

fn layer_unit(path: &str) -> rift_core::SourceUnitId {
    rift_core::SourceUnitId::for_project(&ProjectPath::new(path).expect("path")).expect("unit")
}

/// A base of three files and an overlay that restates `b.mjs` and adds `d.mjs`. `b.mjs`
/// and `c.mjs` of the base and `b.mjs` of the overlay name a runtime declaration.
fn layered_projects() -> (WorkspaceSemantics, WorkspaceSemantics) {
    let local =
        |name: &str| format!("export function {name}() {{}} export function run() {{ {name}(); }}");
    let external =
        "import { readFileSync } from 'node:fs'; export function load() { readFileSync('a'); }";
    let a = source_file("a.mjs", &local("alpha"));
    let b = source_file("b.mjs", &format!("{} {external}", local("beta")));
    let c = source_file("c.mjs", &format!("{} {external}", local("gamma")));
    let base = static_project(&[&a, &b, &c], 7, None);
    let changed = source_file("b.mjs", &format!("{} {external}", local("delta")));
    let added = source_file("d.mjs", &local("epsilon"));
    let overlay = static_project(&[&changed, &added], 8, None);
    (base, overlay)
}

#[test]
fn layered_usages_read_every_overlay_file_before_the_unshadowed_base_files() {
    use rift_provider::RowLayer;

    let (base, overlay) = layered_projects();
    let shadowed = layer_unit("b.mjs");
    let row =
        |usage: &crate::StaticUsage<'_>| (usage.binding.unit().clone(), usage.range, usage.role);
    let of = |view: &WorkspaceSemantics, layer: RowLayer, path: &str| {
        view.file_static_usages(&layer_unit(path))
            .map(|usage| (layer, row(&usage)))
            .collect::<Vec<_>>()
    };
    let base_a = of(&base, RowLayer::Base, "a.mjs");
    let base_b = of(&base, RowLayer::Base, "b.mjs");
    let base_c = of(&base, RowLayer::Base, "c.mjs");
    let own_b = of(&overlay, RowLayer::Overlay, "b.mjs");
    let own_d = of(&overlay, RowLayer::Overlay, "d.mjs");
    assert!(!base_a.is_empty() && !own_d.is_empty());
    assert!(base_b.len() > base_a.len(), "b adds external usages");
    assert!(base_c.len() > base_a.len(), "c adds external usages");
    assert!(
        own_b.len() > own_d.len(),
        "the overlay's b adds external usages"
    );
    let resolution = &base.static_resolution;
    let every = resolution.occurrences.len() + resolution.external.len();
    assert!(base_a.len() + base_b.len() + base_c.len() <= every);

    let hidden = |unit: &rift_core::SourceUnitId| *unit == shadowed;
    let read = overlay
        .layered_static_usages(&base, &hidden)
        .map(|(layer, usage)| (layer, row(&usage)))
        .collect::<Vec<_>>();
    // The whole ordered answer: overlay files, external rows included, then base files.
    let expected = [own_b, own_d, base_a.clone(), base_c.clone()].concat();
    assert_eq!(read, expected);
    let files = overlay
        .layered_occurrence_files(&base, &hidden)
        .map(|(layer, unit)| (layer, unit.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        files,
        [
            (RowLayer::Overlay, layer_unit("b.mjs")),
            (RowLayer::Overlay, layer_unit("d.mjs")),
            (RowLayer::Base, layer_unit("a.mjs")),
            (RowLayer::Base, layer_unit("c.mjs")),
        ]
    );

    // A deleted file is shadowed with no overlay row: the base still loses only its rows.
    let empty = static_project(&[], 9, None);
    let read = empty
        .layered_static_usages(&base, &hidden)
        .map(|(layer, usage)| (layer, row(&usage)))
        .collect::<Vec<_>>();
    assert_eq!(read, [base_a, base_c].concat());
}

#[test]
fn static_uses_by_file_are_the_static_uses_of_the_whole_build() {
    let (base, _) = layered_projects();
    let whole = base.static_uses().collect::<Vec<_>>();
    assert!(whole.iter().any(|used| used.target_owner.is_some()));
    assert!(whole.iter().any(|used| used.owner.is_some()));

    let mut rows = 0;
    for path in ["a.mjs", "b.mjs", "c.mjs"] {
        let unit = layer_unit(path);
        let stated = base.file_static_uses(&unit).collect::<Vec<_>>();
        let expected = whole
            .iter()
            .filter(|used| *used.source.unit() == unit)
            .cloned()
            .collect::<Vec<_>>();
        assert!(!stated.is_empty());
        assert_eq!(stated, expected, "{path}");
        rows += stated.len();
    }
    assert_eq!(rows, whole.len());
    assert_eq!(base.file_static_uses(&layer_unit("d.mjs")).count(), 0);
}

/// How many times the work `operation` names ended in `records`.
fn ended(records: &[rift_tracing::LogRecord], operation: &str) -> usize {
    records
        .iter()
        .filter(|record| {
            record.message() == operation && record.fields().contains("\"span\":\"closed\"")
        })
        .count()
}

/// The count of a whole publication leaves the count of each file behind, so an edit over it
/// reads no row of the files it does not answer for.
#[test]
fn a_counted_publication_counts_the_uses_of_no_file_again() {
    let (base, _) = layered_projects();
    let shadowed = layer_unit("b.mjs");
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .install()
        .expect("recorder");
    assert_eq!(base.static_use_count(), base.static_uses().count());
    let counted = drain.queued_records();
    let stated = base.static_use_count_in(&|unit| *unit == shadowed);
    let counted_again = drain.queued_records();
    drop(recorder);
    assert_eq!(ended(&counted, "analysis.static_use_counts"), 1);
    assert_eq!(ended(&counted_again, "analysis.static_use_counts"), 0);
    assert!(stated > 0, "the file states uses");
    assert_eq!(stated, base.file_static_uses(&shadowed).count());
}

/// The first edit over a prepared publication reads its rows for no table of the whole
/// project.
#[test]
fn an_edit_over_a_prepared_publication_builds_no_table_of_it() {
    let (base, _) = layered_projects();
    assert!(
        !base.edits_prepared(),
        "a build leaves the tables to a reader"
    );
    base.prepare_edits();
    assert!(base.edits_prepared());
    assert!(
        base.static_use_files.get().is_some(),
        "an edit compares the rows of its files with those of the base"
    );
    assert!(!base.counts_prepared(), "no edit waits for the counts");
    let _ = base.static_use_count();
    assert!(base.counts_prepared());
    let changed = std::collections::BTreeSet::from([ProjectPath::new("b.mjs").expect("path")]);
    let none = std::collections::BTreeSet::new();
    let shadowed = layer_unit("b.mjs");
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .install()
        .expect("recorder");
    let invalidated = base.invalidated_by(&changed, &none, &none, &none);
    let _ = base.static_use_count_in(&|unit| *unit == shadowed);
    drop(recorder);
    assert!(invalidated.is_superset(&changed));
    let records = drain.queued_records();
    assert_eq!(ended(&records, "analysis.invalidated_files"), 1);
    for table in ["analysis.file_users", "analysis.static_use_counts"] {
        assert_eq!(ended(&records, table), 0, "{table}");
    }
}

/// What an edit over a prepared publication reads of it by file comes from the tables that
/// publication holds, so it makes none and grows by nothing.
#[test]
fn an_edit_takes_the_rows_of_a_prepared_publication_from_its_tables() {
    use get_size2::GetSize as _;

    let (base, mut overlay) = layered_projects();
    base.prepare_edits();
    let held = base.get_heap_size();
    let path = |name: &str| ProjectPath::new(name).expect("project path");
    // The edit left `c.mjs` to the base and answers for it: another file moved what it names.
    overlay.static_resolution.left_to_base = std::iter::once(path("c.mjs")).collect();
    let answered = ["b.mjs", "c.mjs", "d.mjs"].map(path).into_iter().collect();
    let overlay = overlay.answering(&answered, &base);

    let unit = layer_unit("c.mjs");
    let rows = |view: &WorkspaceSemantics| {
        let rows = view.file_static_usages(&unit);
        let rows = rows.map(|row| (row.range, row.role, row.target_source.cloned()));
        rows.collect::<Vec<_>>()
    };
    let counts = |view: &WorkspaceSemantics| {
        let counts = view.usage_counts_in(&unit).into_iter();
        let counts = counts.map(|(target, count)| (target.clone(), count));
        counts.collect::<Vec<_>>()
    };
    assert!(!rows(&base).is_empty() && !counts(&base).is_empty());
    assert_eq!(rows(&overlay), rows(&base));
    assert_eq!(counts(&overlay), counts(&base));
    assert!(base.states_occurrences(&unit));
    let hidden = |unit: &rift_core::SourceUnitId| *unit == layer_unit("b.mjs");
    let stating = overlay.layered_occurrence_files(&base, &hidden);
    assert_eq!(stating.count(), 4);
    assert_eq!(base.get_heap_size(), held, "a read made a table");
}

#[test]
fn shutdown_cancels_a_waiter_while_the_shared_builder_is_still_running() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Barrier, mpsc};

    let (base, _) = layered_projects();
    let paused = Barrier::new(2);
    let release = Barrier::new(2);
    let checks = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let builder = scope.spawn(|| {
            base.prepare_uses_cancellable(&|| {
                if checks.fetch_add(1, Ordering::Relaxed) == 1 {
                    paused.wait();
                    release.wait();
                }
                false
            })
        });
        paused.wait();
        let (send, receive) = mpsc::channel();
        let view = &base;
        scope.spawn(move || {
            let polls = AtomicUsize::new(0);
            let result =
                view.prepare_uses_cancellable(&|| polls.fetch_add(1, Ordering::Relaxed) > 0);
            let _ = send.send(result);
        });
        let result = receive.recv_timeout(std::time::Duration::from_secs(5));
        release.wait();
        assert_eq!(result, Ok(false));
        assert!(builder.join().expect("shared builder"));
    });
    assert!(base.uses_prepared());
}

/// The use directory is built once: a read of a prepared publication builds none.
#[test]
fn a_read_of_a_prepared_publication_builds_no_use_directory() {
    let (base, _) = layered_projects();
    assert!(!base.uses_prepared(), "a build leaves it to a reader");
    let looks = std::sync::atomic::AtomicUsize::new(0);
    let cancelled = || looks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 2;
    assert!(!base.prepare_uses_cancellable(&cancelled));
    assert!(
        !base.uses_prepared(),
        "cancelled preparation holds no partial directory"
    );
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .install()
        .expect("recorder");
    assert!(base.prepare_uses_cancellable(&|| false));
    let built = drain.queued_records();
    assert!(base.uses_prepared());
    let _ = base.use_units();
    let built_again = drain.queued_records();
    drop(recorder);
    assert_eq!(ended(&built, "analysis.use_units"), 1);
    assert_eq!(ended(&built_again, "analysis.use_units"), 0);
}

#[test]
fn the_use_directory_of_an_overlay_names_the_files_it_answers_for_alone() {
    let stating = |view: &WorkspaceSemantics| {
        let mut units = view.use_units().stating().to_vec();
        units.sort();
        units
    };
    let (base, _) = layered_projects();
    assert_eq!(stating(&base), ["a.mjs", "b.mjs", "c.mjs"].map(layer_unit));
    let answered = ProjectPath::new("b.mjs").expect("project path");
    let (under, _) = layered_projects();
    let overlay = base.answering(&std::collections::BTreeSet::from([answered]), &under);
    assert_eq!(stating(&overlay), [layer_unit("b.mjs")]);
}

#[test]
fn layered_static_uses_keep_complete_base_rows_of_unshadowed_files() {
    use rift_provider::RowLayer;

    let (base, overlay) = layered_projects();
    let shadowed = layer_unit("b.mjs");
    let hidden = |unit: &rift_core::SourceUnitId| *unit == shadowed;
    let of = |view: &'_ WorkspaceSemantics, layer: RowLayer, path: &str| {
        let unit = layer_unit(path);
        view.static_uses()
            .filter(|used| *used.source.unit() == unit)
            .map(|used| (layer, format!("{used:?}")))
            .collect::<Vec<_>>()
    };
    let expected = [
        of(&overlay, RowLayer::Overlay, "b.mjs"),
        of(&overlay, RowLayer::Overlay, "d.mjs"),
        of(&base, RowLayer::Base, "a.mjs"),
        of(&base, RowLayer::Base, "c.mjs"),
    ]
    .concat();

    let read = overlay
        .layered_static_uses(&base, &hidden)
        .collect::<Vec<_>>();
    let stated = read
        .iter()
        .map(|(layer, used)| (*layer, format!("{used:?}")))
        .collect::<Vec<_>>();
    assert_eq!(stated, expected);
    // A base row that names a runtime declaration keeps its target and target owner.
    let external = |layer: RowLayer| {
        read.iter().any(|(read_layer, used)| {
            *read_layer == layer
                && used.target_owner.is_some()
                && matches!(used.target, rift_provider::NormalizedTarget::Symbol(_))
        })
    };
    assert!(external(RowLayer::Base) && external(RowLayer::Overlay));

    // The same target read by target: both layers answer, the shadowed file's rows left out.
    let target = read
        .iter()
        .find_map(|(_, used)| match (&used.target, used.target_owner) {
            (rift_provider::NormalizedTarget::Symbol(target), Some(_)) => Some(target.clone()),
            _ => None,
        })
        .expect("external target");
    let by_target = overlay
        .layered_static_usage_evidence(&base, &hidden, &target)
        .map(|(layer, usage)| (layer, usage.binding.unit().clone()))
        .collect::<Vec<_>>();
    assert!(by_target.contains(&(RowLayer::Overlay, layer_unit("b.mjs"))));
    assert!(by_target.contains(&(RowLayer::Base, layer_unit("c.mjs"))));
    assert!(!by_target.contains(&(RowLayer::Base, layer_unit("b.mjs"))));
    assert_eq!(base.static_usage_evidence(&target).count(), by_target.len());
}

/// A fixed sequence of numbers (xorshift), so that a failure repeats.
struct Draws(u64);

impl Draws {
    fn below(&mut self, count: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        let count = u64::try_from(count).expect("a small count");
        usize::try_from(self.0 % count).expect("a small index")
    }
}

/// The edits of a chain of builds. Each file goes from each of its texts to every other one,
/// and an edit that was not made yet comes before one that was.
struct Edits {
    draws: Draws,
    /// How many texts each file can have.
    counts: Vec<usize>,
    /// The file, its text before and its text after each edit that was not made yet.
    left: Vec<(usize, usize, usize)>,
}

impl Edits {
    fn new(counts: Vec<usize>) -> Self {
        let of_file = |(file, &count): (usize, &usize)| {
            let pairs = (0..count).flat_map(move |from| (0..count).map(move |to| (from, to)));
            let edits = pairs.filter(|(from, to)| from != to);
            edits.map(move |(from, to)| (file, from, to))
        };
        let left = counts.iter().enumerate().flat_map(of_file).collect();
        Self {
            draws: Draws(0x2545_F491_4F6C_DD1D),
            counts,
            left,
        }
    }

    /// Gives one file of `chosen` another text, or up to `most` files. Returns each with its
    /// new text.
    fn make(&mut self, most: usize, chosen: &mut [usize]) -> Vec<(usize, usize)> {
        let mut made = Vec::<(usize, usize)>::new();
        for _ in 0..=self.draws.below(most) {
            let is_made = |file: usize| made.iter().any(|(earlier, _)| *earlier == file);
            let open = self.left.iter().enumerate();
            let open =
                open.filter(|(_, (file, from, _))| chosen[*file] == *from && !is_made(*file));
            let open = open.map(|(at, _)| at).collect::<Vec<_>>();
            let (file, to) = if open.is_empty() {
                let file = self.draws.below(self.counts.len());
                if is_made(file) {
                    continue;
                }
                let count = self.counts[file];
                (
                    file,
                    (chosen[file] + 1 + self.draws.below(count - 1)) % count,
                )
            } else {
                let (file, _, to) = self.left.remove(open[self.draws.below(open.len())]);
                (file, to)
            };
            chosen[file] = to;
            made.push((file, to));
        }
        made
    }

    fn are_all_made(&self) -> bool {
        self.left.is_empty()
    }

    /// What `made` did to the files at `paths`, for a message.
    fn named(made: &[(usize, usize)], paths: &[&str]) -> String {
        let made = made.iter();
        let made = made.map(|(file, to)| format!("{} takes text {to}", paths[*file]));
        made.collect::<Vec<_>>().join(", ")
    }
}

/// The builds of a chain over a base that moves: each with the files that take another text,
/// and whether the base moves to it.
///
/// First every edit is made, in builds drawn one after the other. Then each file that can be
/// absent goes and comes back over a base that has it. `counts` has the number of texts of
/// each file, and `absent` which text of it is none.
fn overlay_steps(
    counts: Vec<usize>,
    absent: impl Iterator<Item = Option<usize>>,
) -> Vec<(Vec<(usize, usize)>, bool)> {
    const BASE_MOVES_EVERY: usize = 6;
    const DRAWN_MIN: usize = 48;
    const DRAWN_MAX: usize = 96;
    let mut chosen = vec![0_usize; counts.len()];
    let mut edits = Edits::new(counts);
    let mut steps = Vec::new();
    while !edits.are_all_made() || steps.len() < DRAWN_MIN {
        assert!(steps.len() < DRAWN_MAX, "an edit was not made");
        // The base is the first build.
        let build = steps.len() + 2;
        let made = edits.make(2, &mut chosen);
        steps.push((made, build % BASE_MOVES_EVERY == 0));
    }
    let absent = absent.enumerate();
    let absent = absent.filter_map(|(file, absent)| Some((file, absent?)));
    let absent = absent.collect::<Vec<_>>();
    let there = |&(file, absent): &(usize, usize)| (file, usize::from(absent == 0));
    if !absent.is_empty() {
        steps.push((absent.iter().map(there).collect(), true));
    }
    for file in &absent {
        steps.push((vec![*file], false));
        steps.push((vec![there(file)], false));
    }
    steps
}

/// The texts one file of a crate can have, `None` where the file is absent. The library and
/// the binary share the crate name, so each selects its own files.
const MODULE_FILES: &[(&str, &[Option<&str>])] = &[
    (
        "src/lib.rs",
        &[
            Some("pub mod deep;\npub mod shapes;\n"),
            Some("pub mod deep;\n#[path = \"other.rs\"]\npub mod shapes;\n"),
            Some("pub mod deep;\n#[cfg(feature = \"extra\")]\npub mod shapes;\n"),
            Some(
                "cfg_if::cfg_if! { if #[cfg(feature = \"extra\")] { pub mod shapes; } else { pub mod deep; } }\n",
            ),
            Some("pub mod shapes;\n"),
        ],
    ),
    (
        "src/main.rs",
        &[
            Some("mod deep;\nmod shapes;\nfn main() { shapes::run(); }\n"),
            Some("mod deep;\nfn main() { deep::inner::run(); app::deep::inner::run(); }\n"),
            Some("mod deep;\n#[path = \"other.rs\"]\nmod shapes;\nfn main() { shapes::run(); }\n"),
            None,
        ],
    ),
    (
        "src/shapes.rs",
        &[
            Some("pub fn run() { crate::deep::inner::run(); }\n"),
            Some("pub fn run() { crate::deep::inner::run(); crate::deep::inner::run(); }\n"),
            None,
        ],
    ),
    ("src/shapes/mod.rs", &[None, Some("pub fn run() {}\n")]),
    (
        "src/other.rs",
        &[Some("pub fn run() { crate::deep::inner::run(); }\n"), None],
    ),
    (
        "src/deep.rs",
        &[
            Some("pub mod inner;\n"),
            Some("pub mod inner { pub fn run() {} }\n"),
            Some("#[path = \"odd.rs\"]\npub mod inner;\n"),
            Some("#[path = \"other.rs\"]\npub mod inner;\n"),
            Some("include!(\"deep/listed.rs\");\n"),
            Some(""),
        ],
    ),
    (
        "src/deep/inner.rs",
        &[
            Some("pub fn run() { crate::shapes::run(); }\n"),
            Some("#[path = \"../odd.rs\"]\nmod above;\npub fn run() { above::run(); }\n"),
            Some("include!(\"../odd.rs\");\n"),
            None,
        ],
    ),
    (
        "src/deep/listed.rs",
        &[
            Some("pub mod inner;\n"),
            Some("pub mod inner { pub fn run() {} }\n"),
        ],
    ),
    ("src/odd.rs", &[None, Some("pub fn run() {}\n")]),
    (
        "tests/app.rs",
        &[None, Some("mod deep;\nfn runs() { app::shapes::run(); }\n")],
    ),
    ("tests/deep.rs", &[None, Some("pub fn run() {}\n")]),
];

/// The texts the manifest of the crate can have. The second states what the first does.
const MODULE_MANIFESTS: &[&str] = &[
    "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n[features]\nextra = []\n",
    "# A comment.\n[package]\nname = 'app'\nversion = '0.2.0'\nedition = '2021'\n[features]\nextra = []\n",
    "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n[features]\ndefault = ['extra']\nextra = []\n",
    "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\nautotests = false\n[[bin]]\nname = 'tool'\npath = 'src/main.rs'\n[features]\nextra = []\n",
    "[package]\nname = 'app'\nversion = '0.1.0'\n[features]\nextra = []\n",
];

/// Publications that add, remove and move module files, or edit the manifest, equal cold
/// builds. Each update also
/// compares its module selection, the index it reads included, with one built from every
/// file (`Namespaces::select_modules`).
#[test]
fn a_chain_of_module_edits_equals_a_cold_build_at_every_step() {
    const LAST_REVISION: u64 = 97;
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let build = |text: usize, chosen: &[usize], revision, previous: Option<&WorkspaceSemantics>| {
        let metadata = [PackageSource::new(&manifest, MODULE_MANIFESTS[text])];
        let files = MODULE_FILES
            .iter()
            .zip(chosen)
            .filter_map(|((path, texts), &at)| Some(source_file(path, texts[at]?)))
            .collect::<Vec<_>>();
        let files = files.iter().collect::<Vec<_>>();
        project_with_metadata(&files, &metadata, revision, previous)
    };
    let mut text = 0_usize;
    let mut chosen = vec![0_usize; MODULE_FILES.len()];
    let mut draws = Draws(0x9E37_79B9_7F4A_7C15);
    let mut previous = build(text, &chosen, 1, None);
    let mut changed_answers = 0_usize;
    for revision in 2..=LAST_REVISION {
        let mut edits = Vec::new();
        for _ in 0..=draws.below(2) {
            let file = draws.below(MODULE_FILES.len());
            let (path, texts) = MODULE_FILES[file];
            chosen[file] = (chosen[file] + 1 + draws.below(texts.len() - 1)) % texts.len();
            edits.push((path, chosen[file]));
        }
        if draws.below(4) == 0 {
            text = (text + 1 + draws.below(MODULE_MANIFESTS.len() - 1)) % MODULE_MANIFESTS.len();
            edits.push((manifest.as_str(), text));
        }
        let warm = build(text, &chosen, revision, Some(&previous));
        let cold = build(text, &chosen, revision, None);
        let (records, expected) = (warm.graph().records(), cold.graph().records());
        assert_eq!(records, expected, "revision {revision}: {edits:?}");
        let (outputs, expected) = (static_outputs(&warm), static_outputs(&cold));
        assert_eq!(outputs, expected, "revision {revision}: {edits:?}");
        assert_same_uses(&warm, &cold);
        changed_answers += usize::from(outputs != static_outputs(&previous));
        previous = warm;
    }
    assert!(changed_answers > 0, "no edit changed an answer");
}

/// The binary alone reaches `src/other.rs`, so each of its module paths declares the items of
/// the file beside the rows of the file itself, which have no address once there are two.
#[test]
fn a_file_that_comes_to_a_second_module_path_keeps_its_module_and_owners() {
    const ONE_PATH: &str = "pub fn depth() {}\n";
    const TWO_PATHS: &str = "pub fn depth() {}\n#[path = \"other.rs\"]\npub mod inner;\n";
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(&manifest, MODULE_MANIFESTS[3])];
    let library = source_file("src/lib.rs", "pub fn start() {}\n");
    let main = source_file(
        "src/main.rs",
        "mod deep;\n#[path = \"other.rs\"]\nmod shapes;\nfn main() { shapes::run(); }\n",
    );
    let other = "pub fn run() { help(); }\nfn help() {}\n";
    let edited = "fn help() {}\npub fn more() { run(); }\npub fn run() { help(); }\n";
    let mut previous = None;
    for (revision, (deep, other)) in (1..).zip([
        (ONE_PATH, other),
        (TWO_PATHS, other),
        // The file itself changes while both paths reach it.
        (TWO_PATHS, edited),
        (TWO_PATHS, other),
        (ONE_PATH, other),
    ]) {
        let deep = source_file("src/deep.rs", deep);
        let other = source_file("src/other.rs", other);
        let files = [&deep, &library, &main, &other];
        let warm = project_with_metadata(&files, &metadata, revision, previous.as_ref());
        let cold = project_with_metadata(&files, &metadata, revision, None);
        assert_eq!(warm.graph().records(), cold.graph().records());
        assert_same_uses(&warm, &cold);
        let unit = layer_unit("src/other.rs");
        assert!(warm.modules.contains_key(&unit), "revision {revision}");
        previous = Some(warm);
    }
}

/// A worktree over a checkout: the binary comes to reach `src/other.rs` by a second module
/// path, and then the file itself changes, over a checkout with one of the paths and over one
/// with both.
#[test]
fn a_worktree_follows_a_file_at_two_module_paths_of_one_crate() {
    const ONE_PATH: &str = "pub fn depth() {}\n";
    const TWO_PATHS: &str = "pub fn depth() {}\n#[path = \"other.rs\"]\npub mod inner;\n";
    const OTHER: &str = "pub fn run() { help(); }\nfn help() {}\n";
    const EDITED: &str = "fn help() {}\npub fn more() { run(); }\npub fn run() { help(); }\n";
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(&manifest, MODULE_MANIFESTS[3])];
    let library = source_file("src/lib.rs", "pub fn start() {}\n");
    let main = source_file(
        "src/main.rs",
        "mod deep;\n#[path = \"other.rs\"]\nmod shapes;\nfn main() { shapes::run(); }\n",
    );
    // Every text is parsed once: a file the worktree leaves alone is the one of the checkout.
    let deep = [ONE_PATH, TWO_PATHS].map(|text| source_file("src/deep.rs", text));
    let other = [OTHER, EDITED].map(|text| source_file("src/other.rs", text));
    let unit = layer_unit("src/other.rs");
    for base_paths in [0, 1] {
        let files = [&deep[base_paths], &library, &main, &other[0]];
        let base = project_with_metadata(&files, &metadata, 1, None);
        let mut earlier: Option<OverlaidProject> = None;
        for (revision, (paths, text)) in (2..).zip([(1, 0), (1, 1), (0, 1), (1, 1), (1, 0)]) {
            let files = [&deep[paths], &library, &main, &other[text]];
            let edited = [
                (paths != base_paths).then(|| deep[paths].path().clone()),
                (text != 0).then(|| other[text].path().clone()),
            ];
            let changed = edited.into_iter().flatten().collect();
            let follows = (&base, earlier.as_ref());
            let warm = OverlaidProject::build(&files, &metadata, revision, follows, &changed);
            let fresh = project_with_metadata(&files, &metadata, revision, None);
            assert!(fresh.modules.contains_key(&unit), "revision {revision}");
            let step = format!("over {base_paths}, revision {revision}: {paths}, {text}");
            warm.assert_states_the_tree(&base, &Stated::by(&fresh), &step);
            earlier = Some(warm);
        }
    }
}

#[test]
fn a_comment_in_a_manifest_prepares_and_resolves_no_rust_file_again() {
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let library = source_file(
        "src/lib.rs",
        "mod items;\npub fn run() { items::make(); }\n",
    );
    let items = source_file("src/items.rs", "pub fn make() {}\n");
    // A workspace lists its manifest among the documents, a package beside them.
    for listed in [true, false] {
        let build = |text: &str, revision, previous: Option<&WorkspaceSemantics>| {
            if listed {
                let manifest = source_file(manifest.as_str(), text);
                return static_project(&[&manifest, &items, &library], revision, previous);
            }
            let metadata = [PackageSource::new(&manifest, text)];
            project_with_metadata(&[&items, &library], &metadata, revision, previous)
        };
        let first = build(MODULE_MANIFESTS[0], 1, None);
        let warm = build(MODULE_MANIFESTS[1], 2, Some(&first));
        assert!(rust_preparation(&warm).shares_preparation(rust_preparation(&first)));
        let replay = warm.static_resolution.replay.as_deref().expect("a record");
        assert_eq!((replay.recomputed_rust, replay.reused_rust), (0, 2));
        assert_eq!(static_outputs(&warm), static_outputs(&first));
        // Another feature set is prepared again.
        let featured = build(MODULE_MANIFESTS[2], 3, Some(&warm));
        assert!(!rust_preparation(&featured).shares_preparation(rust_preparation(&warm)));
    }
}

/// A Rust file made of slots; each slot holds one of its texts at a time.
struct VariedFile {
    path: &'static str,
    slots: &'static [&'static [&'static str]],
}

/// The body edit of `pad` moves every declaration after it.
const PAD: &[&str] = &[
    "pub fn pad() -> u32 { 1 }\n",
    "pub fn pad() -> u32 { 1 + 1000 + 1000 }\n",
];

/// Each `reads_*` file reaches the other files in one way, so a read missing from its
/// record leaves that file alone behind.
const VARIED_FILES: &[VariedFile] = &[
    VariedFile {
        path: "src/lib.rs",
        slots: &[
            PAD,
            &["", "pub mod late;\n"],
            &[
                "pub mod shapes;\n",
                "mod shapes;\n",
                "#[cfg(feature = \"extra\")]\npub mod shapes;\n",
                "#[path = \"other_shapes.rs\"]\npub mod shapes;\n",
            ],
            &["#[macro_use]\nmod macros;\n", "mod macros;\n"],
            &["pub mod glob;\npub mod make;\npub mod traits;\n"],
            &["pub mod reads_bounds;\npub mod reads_calls;\npub mod reads_closures;\n"],
            &["pub mod reads_deref;\npub mod reads_fields;\npub mod reads_macros;\n"],
            &["pub mod reads_paths;\npub mod reads_sites;\n"],
        ],
    },
    VariedFile {
        path: "src/late.rs",
        slots: &[&["pub fn more() {}\n", "fn more() {}\n"]],
    },
    VariedFile {
        path: "src/macros.rs",
        slots: &[&[
            "macro_rules! shout { () => {}; }\n",
            "#[macro_export]\nmacro_rules! shout { () => {}; }\n",
            "macro_rules! whisper { () => {}; }\n",
        ]],
    },
    VariedFile {
        path: "src/glob.rs",
        slots: &[
            &[
                "pub use crate::make::*;\n",
                "pub use crate::shapes::*;\n",
                "pub use crate::make::other as make;\n",
            ],
            &["", "pub fn make() {}\n"],
        ],
    },
    VariedFile {
        path: "src/make.rs",
        slots: &[
            PAD,
            &[
                "pub fn make() -> crate::shapes::Made { loop {} }\n",
                "pub fn make() -> crate::shapes::Other { loop {} }\n",
                "fn make() -> crate::shapes::Made { loop {} }\n",
            ],
            &["pub fn other() -> crate::shapes::Other { loop {} }\n", ""],
            &[
                "pub struct Holder { pub make: fn() -> crate::shapes::Made, pub inner: crate::shapes::Other }\n",
                "pub struct Holder { pub make: fn() -> crate::shapes::Other, pub inner: crate::shapes::Made }\n",
                "pub struct Holder;\n",
            ],
            &[
                "pub fn with<T, F: Fn(&T)>(value: T, call: F) { call(&value) }\n",
                "pub fn with<F: Fn(&T), T>(call: F, value: T) { call(&value) }\n",
            ],
        ],
    },
    VariedFile {
        path: "src/shapes.rs",
        slots: &[
            PAD,
            &[
                "pub struct Made { pub size: u32 }\n",
                "",
                "pub struct Made;\n",
                "mod hidden { pub struct Made; }\n",
            ],
            &[
                "impl Made { pub fn new() -> Self { loop {} } pub fn act(&self) {} }\n",
                "impl Made { pub fn act(&self) {} }\n",
                "impl Made { fn act(&self) {} }\n",
                "",
            ],
            &[
                "pub struct Other { pub size: u32 }\n",
                "pub enum Other { One, Two { size: u32 } }\n",
            ],
            &["impl Other { pub fn act(&self) {} }\n", ""],
            &["pub struct Wrapped { inner: Made }\n"],
            &[
                "impl std::ops::Deref for Wrapped { type Target = Made; fn deref(&self) -> &Made { &self.inner } }\n",
                "impl std::ops::Deref for Wrapped { type Target = Other; fn deref(&self) -> &Other { loop {} } }\n",
                "",
            ],
            &[
                "",
                "impl crate::traits::Pair for (Made, Other) { fn pair(&self) { self.pair(); } }\n",
                "impl crate::traits::Pair for (Made, Other) { fn pair(&self) {} }\nimpl crate::traits::Two for (Made, Other) {}\n",
            ],
        ],
    },
    VariedFile {
        path: "src/other_shapes.rs",
        slots: &[&["pub struct Made;\nimpl Made { pub fn act(&self) {} }\n"]],
    },
    VariedFile {
        path: "src/traits.rs",
        slots: &[
            PAD,
            &[
                "pub trait Act { fn act(&self); fn also(&self) {} }\n",
                "pub trait Act { fn act(&self); }\n",
            ],
            &[
                "",
                "impl Act for crate::shapes::Made { fn act(&self) {} }\n",
                "impl Act for crate::shapes::Other { fn act(&self) {} }\n",
            ],
            &["pub trait Pair { fn pair(&self); }\npub trait Two {}\n"],
            // The type of the pairs in `shapes.rs`, at another path.
            &["", "impl Two for (Made, Other) {}\n"],
            &[
                "pub const LIMIT: u32 = 1;\n",
                "pub static LIMIT: u32 = 1;\n",
                "",
            ],
        ],
    },
    VariedFile {
        path: "src/reads_bounds.rs",
        slots: &[&[
            "use crate::traits::Act;\npub fn run<T: Act>(value: T) { value.act(); value.also(); }\n",
        ]],
    },
    VariedFile {
        path: "src/reads_calls.rs",
        slots: &[
            &["use crate::glob::*;\n", "use crate::make::make;\n"],
            &["pub fn run() { let made = make(); made.act(); }\n"],
        ],
    },
    VariedFile {
        path: "src/reads_closures.rs",
        slots: &[&[
            "pub fn run(value: crate::shapes::Other) { crate::make::with(value, |taken| { taken.act(); }); }\n",
        ]],
    },
    VariedFile {
        path: "src/reads_deref.rs",
        slots: &[&["pub fn run(wrapped: crate::shapes::Wrapped) { wrapped.act(); }\n"]],
    },
    VariedFile {
        path: "src/reads_fields.rs",
        slots: &[
            &[
                "pub fn call(holder: crate::make::Holder) { let made = (holder.make)(); made.act(); }\n",
            ],
            &[
                "pub fn read(holder: crate::make::Holder) -> u32 { holder.inner.act(); holder.inner.size }\n",
            ],
        ],
    },
    VariedFile {
        path: "src/reads_macros.rs",
        slots: &[&["pub fn run() { shout!(); crate::shout!(); }\n"]],
    },
    VariedFile {
        path: "src/reads_paths.rs",
        slots: &[
            &["use crate::shapes::Made;\nuse crate::traits::{Act, LIMIT};\n"],
            &["pub fn run() -> u32 { Made::new().act(); crate::late::more(); LIMIT }\n"],
            &["pub fn cast(made: Made) { <Made as Act>::act(&made); }\n"],
        ],
    },
    VariedFile {
        path: "src/reads_sites.rs",
        slots: &[
            &["use crate::shapes::{Made, Other};\n"],
            &["pub fn write() -> Made { Made { size: crate::traits::LIMIT } }\n"],
            &["pub fn read(other: Other) { if let Other::Two { size } = other { drop(size); } }\n"],
        ],
    },
    VariedFile {
        path: "tests/common/mod.rs",
        slots: &[
            PAD,
            &[
                "pub struct Here;\nimpl Here { pub fn act(&self) {} }\n",
                "pub struct Here;\n",
            ],
            &[
                "pub fn ready() -> crate::Own { loop {} }\n",
                "pub fn ready() -> Here { Here }\n",
            ],
        ],
    },
    VariedFile {
        path: "tests/first.rs",
        slots: &[
            &["mod common;\npub struct Own;\nfn runs() { common::ready().act(); }\n"],
            &["impl Own { pub fn act(&self) {} }\n", ""],
        ],
    },
    VariedFile {
        path: "tests/second.rs",
        slots: &[
            &["mod common;\npub struct Own;\nfn runs() { common::ready().act(); }\n"],
            &["", "impl Own { pub fn act(&self) {} }\n"],
        ],
    },
];

impl VariedFile {
    fn parsed(&self, chosen: &[usize]) -> IndexedFile {
        let slots = self.slots.iter().zip(chosen);
        let text = slots.map(|(texts, &at)| texts[at]).collect::<String>();
        source_file(self.path, &text)
    }
}

/// A long chain of publications, each one or two edits after the one before, equals a cold
/// build at every step. The chain matters: a body edit moves declarations while the other
/// files are replayed, and a later declaration edit then checks what those files recorded
/// before the move.
#[test]
fn a_chain_of_varied_rust_edits_equals_a_cold_build_at_every_step() {
    const LAST_REVISION: u64 = 65;
    let manifest = ProjectPath::new("Cargo.toml").expect("manifest path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n[features]\nextra = []\n",
    )];
    let mut chosen = VARIED_FILES
        .iter()
        .map(|file| vec![0_usize; file.slots.len()])
        .collect::<Vec<_>>();
    let mut sources = VARIED_FILES
        .iter()
        .zip(&chosen)
        .map(|(file, chosen)| file.parsed(chosen))
        .collect::<Vec<_>>();
    let mut editable = Vec::new();
    for (file, varied) in VARIED_FILES.iter().enumerate() {
        for (slot, texts) in varied.slots.iter().enumerate() {
            if texts.len() > 1 {
                editable.push((file, slot, texts.len()));
            }
        }
    }
    let build = |sources: &[IndexedFile], revision, previous: Option<&WorkspaceSemantics>| {
        let files = sources.iter().collect::<Vec<_>>();
        project_with_metadata(&files, &metadata, revision, previous)
    };
    let mut draws = Draws(0x9E37_79B9_7F4A_7C15);
    let mut previous = build(&sources, 1, None);
    let (mut reused, mut changed_answers) = (0_usize, 0_usize);
    for revision in 2..=LAST_REVISION {
        let mut edits = Vec::new();
        for _ in 0..=draws.below(2) {
            let (file, slot, texts) = editable[draws.below(editable.len())];
            let at = (chosen[file][slot] + 1 + draws.below(texts - 1)) % texts;
            chosen[file][slot] = at;
            sources[file] = VARIED_FILES[file].parsed(&chosen[file]);
            edits.push((VARIED_FILES[file].path, slot, at));
        }
        let warm = build(&sources, revision, Some(&previous));
        let cold = build(&sources, revision, None);
        let (records, expected) = (warm.graph().records(), cold.graph().records());
        assert_eq!(records, expected, "revision {revision}: {edits:?}");
        let (outputs, expected) = (static_outputs(&warm), static_outputs(&cold));
        assert_eq!(outputs, expected, "revision {revision}: {edits:?}");
        assert_same_uses(&warm, &cold);
        let replay = warm.static_resolution.replay.as_deref().expect("a record");
        reused += replay.reused_rust;
        changed_answers += usize::from(outputs != static_outputs(&previous));
        previous = warm;
    }
    assert!(reused > 0, "no file was replayed");
    assert!(changed_answers > 0, "no edit changed an answer");
}

/// How many files of a [`Crowd`] import its shared file.
const READERS: usize = 8;

/// A tree in which many files import one, and a branch with declarations of its own.
struct Crowd {
    manifest: (&'static str, &'static str),
    /// The file every reader imports.
    shared: &'static str,
    /// A line an edit puts above its declarations.
    line: &'static str,
    base: Vec<(String, String)>,
    /// What the branch holds: a reader with a declaration more, then files the base lacks.
    own: Vec<(String, String)>,
    /// A reader, and the call its body makes once more after an edit.
    body: (&'static str, &'static str),
    /// The reader that is removed and added again.
    removed: &'static str,
}

impl Crowd {
    /// The readers, each of which also names the one after it.
    fn readers(
        path: impl Fn(usize) -> String,
        text: impl Fn(usize) -> String,
    ) -> Vec<(String, String)> {
        (0..READERS)
            .map(|number| (path(number), text((number + 1) % READERS)))
            .collect()
    }

    fn rust() -> Self {
        let modules = (0..READERS)
            .map(|number| format!("pub mod r{number};\n"))
            .chain(["pub mod shared;\n".to_owned()])
            .collect::<String>();
        let text = |next: usize| {
            format!(
                "use crate::shared::{{go, Held}};\npub fn run(held: &Held) {{\n    held.act();\n    \
                 go().act();\n    crate::r{next}::run(held);\n}}\n"
            )
        };
        let mut base = Self::readers(|number| format!("src/r{number}.rs"), text);
        base.push((
            "src/shared.rs".to_owned(),
            "pub struct Held;\nimpl Held { pub fn act(&self) {} }\npub fn go() -> Held { Held }\n"
                .to_owned(),
        ));
        base.push(("src/lib.rs".to_owned(), modules.clone()));
        let more = "pub fn own() -> crate::shared::Held { crate::shared::go() }\n";
        Self {
            manifest: APP,
            shared: "src/shared.rs",
            line: "// Above.\n",
            base,
            own: vec![
                ("src/r1.rs".to_owned(), format!("{}{more}", text(2))),
                ("src/lib.rs".to_owned(), format!("{modules}pub mod own;\n")),
                (
                    "src/own.rs".to_owned(),
                    "pub fn mine() { crate::r1::own().act(); }\n".to_owned(),
                ),
            ],
            body: ("src/r3.rs", "    go().act();\n"),
            removed: "src/r5.rs",
        }
    }

    fn python() -> Self {
        let text = |next: usize| {
            format!(
                "from app import r{next}\nfrom app.shared import Held, go\n\ndef run(held):\n    \
                 Held().act()\n    go()\n    return r{next}.run(held)\n"
            )
        };
        let mut base = Self::readers(|number| format!("app/r{number}.py"), text);
        base.push(("app/__init__.py".to_owned(), String::new()));
        base.push((
            "app/shared.py".to_owned(),
            "class Held:\n    def act(self):\n        return 1\n\ndef go():\n    return Held()\n"
                .to_owned(),
        ));
        let more = "\ndef own():\n    return go()\n";
        Self {
            manifest: (
                "pyproject.toml",
                "[project]\nname = 'app'\nversion = '1.0.0'\n",
            ),
            shared: "app/shared.py",
            line: "# Above.\n",
            base,
            own: vec![
                ("app/r1.py".to_owned(), format!("{}{more}", text(2))),
                (
                    "app/own.py".to_owned(),
                    "from app.r1 import own\n\ndef mine():\n    return own()\n".to_owned(),
                ),
            ],
            body: ("app/r3.py", "    go()\n"),
            removed: "app/r5.py",
        }
    }

    fn typescript() -> Self {
        let text = |next: usize| {
            format!(
                "import {{ Held, go }} from './shared';\nimport {{ run as next }} from './r{next}';\n\
                 export function run(held: Held): number {{\n    go().act();\n    \
                 return next(held);\n}}\n"
            )
        };
        let mut base = Self::readers(|number| format!("web/r{number}.ts"), text);
        base.push((
            "web/shared.ts".to_owned(),
            "export class Held { act(): number { return 1; } }\n\
             export function go(): Held { return new Held(); }\n"
                .to_owned(),
        ));
        let more = "export function own(): Held { return go(); }\n";
        Self {
            manifest: (
                "package.json",
                "{\"name\": \"web\", \"version\": \"1.0.0\"}\n",
            ),
            shared: "web/shared.ts",
            line: "// Above.\n",
            base,
            own: vec![
                ("web/r1.ts".to_owned(), format!("{}{more}", text(2))),
                (
                    "web/own.ts".to_owned(),
                    "import { own } from './r1';\nexport function mine() { return own(); }\n"
                        .to_owned(),
                ),
            ],
            body: ("web/r3.ts", "    go().act();\n"),
            removed: "web/r5.ts",
        }
    }
}

/// The room the recorded passes of a build have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Room {
    /// Half of what they would take.
    Half,
    Nothing,
}

/// The passes the builds of a chain threw out and held.
#[derive(Debug, Default)]
struct Crowding {
    builds: usize,
    /// The builds that threw a pass out, and those that held one.
    throwing: usize,
    holding: usize,
}

impl Crowding {
    /// Runs `build` with less room than its passes take, which a run with the usual room
    /// tells.
    fn build(
        &mut self,
        room: Room,
        build: impl Fn(Option<usize>) -> WorkspaceSemantics,
    ) -> WorkspaceSemantics {
        let ample = build(None);
        let ample = ample.static_replay().expect("a record");
        let (passes, answers, others) = ample.charges();
        let maximum = match room {
            Room::Half => others + answers + passes / 2,
            Room::Nothing => 0,
        };
        let crowded = build(Some(maximum));
        let held = crowded.static_replay().expect("a record").held_passes();
        self.builds += 1;
        self.throwing += usize::from(held < ample.held_passes());
        self.holding += usize::from(held > 0);
        crowded
    }

    /// The chain proves something only when most of its builds were short of room.
    fn check(&self, room: Room) {
        assert!(self.throwing * 2 > self.builds, "{room:?}: {self:?}");
        match room {
            Room::Half => assert!(self.holding * 2 > self.builds, "{self:?}"),
            Room::Nothing => assert_eq!(self.holding, 0, "{self:?}"),
        }
    }
}

type Tree = std::collections::BTreeMap<String, IndexedFile>;

/// The files `branch` does not hold as `base` does, those it lacks included.
fn differing_files(branch: &Tree, base: &Tree) -> std::collections::BTreeSet<ProjectPath> {
    let removed = base.keys().filter(|path| !branch.contains_key(*path));
    branch
        .iter()
        .filter(|(path, file)| {
            base.get(*path)
                .is_none_or(|held| held.source() != file.source())
        })
        .map(|(path, _)| path)
        .chain(removed)
        .map(|path| ProjectPath::new(path.as_str()).expect("source path"))
        .collect()
}

/// What an edge states, whatever publication holds it.
fn stated_edge(edge: &rift_provider::NormalizedEdge) -> String {
    let source = edge.source().reference();
    let (target, place) = (edge.target(), edge.target_source());
    let stated = (edge.kind(), target, place, edge.derivation());
    format!("{:?}", (source, stated, edge.occurrence()))
}

/// Compares the symbols and the edges of `built`, the whole tree of an overlay, with those of
/// `cold`, and returns what the overlay keeps. The edges a file states are read from the
/// overlay when it answers for the file, and from `base` when it does not.
fn compared_with_cold(
    built: WorkspaceSemantics,
    (files, changed): (&[&IndexedFile], &std::collections::BTreeSet<ProjectPath>),
    (base, cold): (&WorkspaceSemantics, &WorkspaceSemantics),
    step: &str,
) -> OverlaidProject {
    assert_eq!(built.graph().records(), cold.graph().records(), "{step}");
    assert_eq!(built.modules, cold.modules, "{step}");
    let mut edges = built
        .graph()
        .edges()
        .iter()
        .filter(|edge| edge.occurrence().is_none())
        .map(stated_edge)
        .collect::<Vec<_>>();
    let overlay = OverlaidProject::answering(built, files, base, changed);
    let answers = |unit: &rift_core::SourceUnitId| {
        ProjectPath::new(unit.key().as_str()).is_ok_and(|path| overlay.answered.contains(&path))
    };
    let left_to_base = base.graph().edges().iter().filter(|edge| {
        edge.occurrence()
            .is_some_and(|occurrence| !answers(occurrence.unit()))
    });
    let own = overlay.semantics.graph().edges().iter();
    edges.extend(own.chain(left_to_base).map(stated_edge));
    edges.sort();
    let mut expected = cold
        .graph()
        .edges()
        .iter()
        .map(stated_edge)
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(edges, expected, "{step}");

    let mut uses = overlay
        .semantics
        .layered_static_uses(base, &answers)
        .map(|(layer, used)| {
            let view = match layer {
                rift_provider::RowLayer::Overlay => &overlay.semantics,
                rift_provider::RowLayer::Base => base,
            };
            format!("{:?}", (view.use_owner(&used), &used))
        })
        .collect::<Vec<_>>();
    uses.sort();
    let mut expected = cold
        .static_uses()
        .map(|used| format!("{:?}", (cold.use_owner(&used), &used)))
        .collect::<Vec<_>>();
    expected.sort();
    assert!(!expected.is_empty(), "{step}: nothing to compare");
    assert_eq!(uses, expected, "{step}");
    overlay
}

/// Edits a branch whose builds, and those of its base, have too little room for their passes.
/// A pass without room runs again in the next build. Whichever they are, no build loses or
/// keeps a symbol or an edge that a build from nothing does not state.
fn assert_little_room_changes_no_answer(crowd: &Crowd, room: Room) {
    let manifest = ProjectPath::new(crowd.manifest.0).expect("manifest path");
    let metadata = [PackageSource::new(&manifest, crowd.manifest.1)];
    let parse = |(path, text): &(String, String)| (path.clone(), source_file(path, text));
    let mut base_files = crowd.base.iter().map(parse).collect::<Tree>();
    let mut branch = base_files.clone();
    branch.extend(crowd.own.iter().map(parse));

    let shared = base_files[crowd.shared].clone();
    let below = source_file(crowd.shared, &format!("{}{}", crowd.line, shared.source()));
    let (edited, call) = crowd.body;
    let text = base_files[edited].source();
    assert!(text.contains(call));
    let body = source_file(edited, &text.replacen(call, &call.repeat(2), 1));
    let removed = base_files[crowd.removed].clone();
    // Each step: its name, the file it writes or removes, and whether the base moves first.
    let steps = [
        ("the branch", None, false),
        (
            "a line above",
            Some((crowd.shared, Some(below.clone()))),
            false,
        ),
        (
            "the line taken back",
            Some((crowd.shared, Some(shared))),
            false,
        ),
        ("a body", Some((edited, Some(body))), false),
        ("a removed file", Some((crowd.removed, None)), false),
        (
            "the file added again",
            Some((crowd.removed, Some(removed))),
            false,
        ),
        ("a moved base", None, true),
        (
            "a line above over it",
            Some((crowd.shared, Some(below))),
            false,
        ),
    ];

    let mut crowding = Crowding::default();
    let whole_base = |files: &Tree, revision, crowding: &mut Crowding| {
        let files = files.values().collect::<Vec<_>>();
        crowding.build(room, |room| {
            let followed = Followed {
                previous: None,
                prepared: None,
                overlaid: None,
                room,
            };
            project_following(&files, &metadata, revision, followed)
        })
    };
    let mut base = whole_base(&base_files, 1, &mut crowding);
    let mut earlier: Option<OverlaidProject> = None;
    for ((step, edit, moves), revision) in steps.into_iter().zip(2..) {
        if moves {
            // The base takes the edited body and the first of the branch's own files.
            for path in [edited, crowd.own[0].0.as_str()] {
                base_files.insert(path.to_owned(), branch[path].clone());
            }
            base = whole_base(&base_files, revision, &mut crowding);
        }
        match edit {
            Some((path, Some(file))) => drop(branch.insert(path.to_owned(), file)),
            Some((path, None)) => drop(branch.remove(path)),
            None => {}
        }
        let files = branch.values().collect::<Vec<_>>();
        let changed = differing_files(&branch, &base_files);
        let follows = (&base, earlier.as_ref());
        let built = crowding.build(room, |room| {
            OverlaidProject::whole(&files, &metadata, revision, follows, (&changed, room))
        });
        let cold = project_with_metadata(&files, &metadata, revision, None);
        let step = format!("{step}, {room:?}");
        let overlay =
            compared_with_cold(built, (files.as_slice(), &changed), (&base, &cold), &step);
        earlier = Some(overlay);
    }
    crowding.check(room);
}

#[test]
fn rust_passes_an_overlay_has_no_room_for_lose_no_symbol_and_no_edge() {
    for room in [Room::Half, Room::Nothing] {
        assert_little_room_changes_no_answer(&Crowd::rust(), room);
    }
}

#[test]
fn python_passes_an_overlay_has_no_room_for_lose_no_symbol_and_no_edge() {
    for room in [Room::Half, Room::Nothing] {
        assert_little_room_changes_no_answer(&Crowd::python(), room);
    }
}

#[test]
fn typescript_passes_an_overlay_has_no_room_for_lose_no_symbol_and_no_edge() {
    for room in [Room::Half, Room::Nothing] {
        assert_little_room_changes_no_answer(&Crowd::typescript(), room);
    }
}

/// The files of a project whose `READERS` files all call both functions of one, the text of
/// that one, and the statement in its first body.
fn widely_read(hub: &str) -> (Tree, String, &'static str) {
    const READERS: usize = 24;
    let extension = extension_of(hub);
    let (first, body, calls) = match extension {
        "py" => (
            "def first():\n    return 1\n\n\n",
            "return 1",
            "from hub import first, second\n\n\ndef run():\n    first()\n    second()\n",
        ),
        "rs" => (
            "pub fn first() -> u8 { 1 }\n",
            "{ 1 }",
            "use crate::hub::{first, second};\npub fn run() { first(); second(); }\n",
        ),
        _ => (
            "export function first() { return 1; }\n",
            "return 1;",
            "import { first, second } from './hub';\n\
             export function run() { first(); second(); }\n",
        ),
    };
    let text = format!("{first}{}", first.replace("first", "second"));
    let reader = |number: usize| (hub.replace("hub", &format!("r{number}")), calls.to_owned());
    let root = (extension == "rs").then(|| {
        let modules = (0..READERS).map(|number| format!("pub mod r{number};\n"));
        let modules = modules.chain(["pub mod hub;\n".to_owned()]);
        ("src/lib.rs".to_owned(), modules.collect::<String>())
    });
    let tree = (0..READERS)
        .map(reader)
        .chain([(hub.to_owned(), text.clone())])
        .chain(root)
        .map(|(path, text)| {
            let file = source_file(&path, &text);
            (path, file)
        })
        .collect();
    (tree, text, body)
}

/// The body of a widely read function is edited again and again, and one of its readers in
/// between. No build resolves another reader, with or without a record, and each names the
/// present place of what it calls.
#[test]
fn an_edit_of_a_body_resolves_none_of_its_readers_when_few_records_have_room() {
    let cold = Followed {
        previous: None,
        prepared: None,
        overlaid: None,
        room: None,
    };
    let cargo = [(ProjectPath::new(APP.0).expect("a path"), APP.1.to_owned())];
    for (hub, manifests) in [
        ("hub.ts", &cargo[..0]),
        ("hub.py", &cargo[..0]),
        ("src/hub.rs", &cargo[..]),
    ] {
        let (base_tree, hub_text, body) = widely_read(hub);
        let ample = reaching_project(manifests, &base_tree, 1, cold);
        let (passes, answers, others) = ample.static_replay().expect("a record").charges();
        let room = Some(others + answers + passes / 2);
        let base = reaching_project(manifests, &base_tree, 1, Followed { room, ..cold });
        let settled = base.static_replay().expect("a record").settled_passes();
        assert!(settled > 0, "{hub}: every record has room");

        // The record of a build compares an edited file with the one it was made from while
        // that one is held, as an index holds the files of its last build during the next.
        let mut last: Option<(Tree, OverlaidProject)> = None;
        for revision in 2..7_u64 {
            let step = format!("{hub}: revision {revision}");
            let (last_tree, earlier) = match &last {
                Some((tree, overlay)) => (tree, Some(&overlay.semantics)),
                None => (&base_tree, None),
            };
            // Revisions 4 and 5 leave the body as revision 3 has it and edit a reader.
            let edit = if revision < 6 {
                revision.min(3)
            } else {
                revision
            };
            let longer = body.replace('1', &format!("1 + {}", edit * 1000));
            let text = hub_text.replacen(body, &longer, 1);
            let mut tree = last_tree.clone();
            if tree[hub].source() != text {
                tree.insert(hub.to_owned(), source_file(hub, &text));
            }
            if revision > 3 {
                let reader = hub.replace("hub", "r0");
                let text = base_tree[&reader].source();
                // One Rust build that sees an edit of a declaration as well has to resolve
                // the readers of an edited body that keep no record.
                let named = if extension_of(hub) == "rs" {
                    revision.min(5)
                } else {
                    revision
                };
                let text = text.replace("run", &format!("run{named}"));
                if tree[&reader].source() != text {
                    tree.insert(reader.clone(), source_file(&reader, &text));
                }
            }
            let changed = differing_files(&tree, &base_tree);
            let overlaid = OverlaidResolution {
                base: &base,
                earlier,
            };
            let over_base = Followed {
                previous: Some(&base),
                prepared: None,
                overlaid: Some((overlaid, &changed)),
                room,
            };
            let built = reaching_project(manifests, &tree, revision, over_base);
            let resolved = built.static_replay().expect("a record").recomputed;
            // The files that differ from the base, and at most one that goes through all files.
            let edited = if revision > 3 { 2 } else { 1 };
            assert!(resolved <= edited + 1, "{step}: {resolved} files resolved");
            let placed_again = built.static_resolution.placed_again.len();
            assert!(placed_again > 0, "{step}: no rows were taken over");
            let from_nothing = reaching_project(manifests, &tree, revision, cold);
            let files = tree.values().collect::<Vec<_>>();
            let overlay = compared_with_cold(
                built,
                (files.as_slice(), &changed),
                (&base, &from_nothing),
                &step,
            );
            // Reads of the rows of one target meet them in this order.
            let in_order = |view: &WorkspaceSemantics| {
                view.static_uses()
                    .filter(|used| {
                        let path = ProjectPath::new(used.source.unit().key().as_str());
                        path.is_ok_and(|path| overlay.answered.contains(&path))
                    })
                    .map(|used| format!("{used:?}"))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                in_order(&overlay.semantics),
                in_order(&from_nothing),
                "{step}"
            );
            last = Some((tree, overlay));
        }
    }
}

/// The files of a Rust project where every pass has something to do in each reader: calls,
/// methods, macros, and constants as patterns. `src/shared.rs` is a source of two crates, and
/// `src/elsewhere.rs` implements a type of another file.
fn varied_readers() -> Tree {
    const READERS: usize = 6;
    const FILES: [(&str, &str); 6] = [
        (
            "src/macros.rs",
            "pub fn above() -> u8 {\n    1\n}\n\
             macro_rules! twice {\n    ($value:expr) => {\n        $value + $value\n    };\n}\n\
             #[macro_export]\nmacro_rules! once {\n    ($value:expr) => {\n        $value\n    \
             };\n}\n",
        ),
        (
            "src/limits.rs",
            "pub fn width() -> u8 {\n    1\n}\npub const LOW: u8 = 1;\npub const HIGH: u8 = 9;\n",
        ),
        (
            "src/hub.rs",
            "pub struct Held;\npub fn first() -> u8 {\n    1\n}\n\
             impl Held {\n    pub fn act(&self) -> u8 {\n        2\n    }\n}\n\
             pub fn second() -> Held {\n    Held\n}\n\
             pub trait Side {\n    fn side(&self) -> u8;\n}\n\
             impl Side for Held {\n    fn side(&self) -> u8 {\n        3\n    }\n}\n",
        ),
        (
            "src/elsewhere.rs",
            "impl crate::hub::Held {\n    pub fn more(&self) -> u8 {\n        \
             self.act()\n    }\n}\n",
        ),
        (
            "src/shared.rs",
            "pub fn go() -> u8 {\n    1\n}\npub fn back() -> u8 {\n    go()\n}\n",
        ),
        (
            "src/main.rs",
            "mod shared;\nfn main() {\n    shared::back();\n    app::hub::first();\n}\n",
        ),
    ];
    let readers = (0..READERS).map(|number| {
        let more = "    held.act();\n".repeat(number);
        let text = format!(
            "use crate::hub::{{first, second, Held, Side}};\nuse crate::limits::{{HIGH, LOW}};\n\n\
             pub fn run(held: &Held, value: u8) -> u8 {{\n    let made = second();\n{more}    \
             let sum = twice!(first()) + once!(held.side());\n    match value {{\n        \
             LOW => made.act(),\n        HIGH => made.more() + crate::shared::back(),\n        \
             other => other + held.act() + sum,\n    }}\n}}\n"
        );
        (format!("src/r{number}.rs"), text)
    });
    let modules = ["hub", "limits", "elsewhere", "shared"].map(str::to_owned);
    let modules = modules
        .into_iter()
        .chain((0..READERS).map(|number| format!("r{number}")))
        .map(|module| format!("pub mod {module};\n"));
    let root = ["#[macro_use]\nmod macros;\n".to_owned()];
    let root = root.into_iter().chain(modules).collect::<String>();
    let files = FILES.map(|(path, text)| (path.to_owned(), text.to_owned()));
    readers
        .chain(files)
        .chain([("src/lib.rs".to_owned(), root)])
        .map(|(path, text)| {
            let file = source_file(&path, &text);
            (path, file)
        })
        .collect()
}

/// Edits of [`varied_readers`] in their order, each over those before it: its name, the file,
/// and the text it replaces there.
const VARIED_EDITS: [(&str, &str, &str, &str); 12] = [
    ("a body", "src/hub.rs", "    1\n", "    1 + 1\n"),
    ("the same body", "src/hub.rs", "1 + 1\n", "1 + 1 + 1\n"),
    ("above constants", "src/limits.rs", "    1\n", "    1 + 2\n"),
    ("above macros", "src/macros.rs", "    1\n", "    1 + 2\n"),
    (
        "a reader",
        "src/r3.rs",
        "    match",
        "    first();\n    match",
    ),
    ("two crates", "src/shared.rs", "    1\n", "    1 + 1\n"),
    (
        "a method elsewhere",
        "src/elsewhere.rs",
        "Held {\n",
        "Held {\n    pub fn less(&self) -> u8 {\n        0\n    }\n",
    ),
    (
        "a signature",
        "src/hub.rs",
        "second() -> Held",
        "second() -> crate::hub::Held",
    ),
    ("a method body", "src/hub.rs", "  2\n", "  2 + 2\n"),
    // The pattern of this name binds a local from here on, until the constant is back.
    (
        "a constant gone",
        "src/limits.rs",
        "pub const HIGH: u8 = 9;\n",
        "",
    ),
    (
        "the constant back",
        "src/limits.rs",
        "pub const LOW",
        "pub const HIGH: u8 = 9;\npub const LOW",
    ),
    ("the last body", "src/hub.rs", "  3\n", "  3 + 3\n"),
];

/// The readers of a Rust file keep the rows the base states of them when only bodies changed
/// in what they read, whichever of their passes have a record. After each edit, and after the
/// edits are folded into the next base, the tree states what its build from nothing does.
#[test]
fn rust_readers_without_every_record_equal_a_cold_build_after_each_edit() {
    const EDITS_FOLDED: usize = 6;
    let manifests = [(ProjectPath::new(APP.0).expect("a path"), APP.1.to_owned())];
    let cold = Followed {
        previous: None,
        prepared: None,
        overlaid: None,
        room: None,
    };
    let first_tree = varied_readers();
    let ample = reaching_project(&manifests, &first_tree, 1, cold);
    let (passes, answers, others) = ample.static_replay().expect("a record").charges();
    // The files that took present places without a record of their first pass, and with a
    // record of only some passes.
    let (mut without_first, mut with_some) = (0, 0);
    for quarters in 1..4 {
        let room = Some(others + answers + passes * quarters / 4);
        let limited = Followed { room, ..cold };
        let mut base_tree = first_tree.clone();
        let mut base = reaching_project(&manifests, &base_tree, 1, limited);
        let mut tree = base_tree.clone();
        let mut earlier: Option<OverlaidProject> = None;
        for ((number, edit), revision) in (1..).zip(VARIED_EDITS).zip(2..) {
            let (name, path, from, to) = edit;
            let step = format!("{name}, {quarters} quarters");
            // The files of the last build are held during this one, as an index holds them.
            let last_tree = tree.clone();
            let text = last_tree[path].source();
            assert!(text.contains(from), "{step}");
            tree.insert(
                path.to_owned(),
                source_file(path, &text.replacen(from, to, 1)),
            );
            let changed = differing_files(&tree, &base_tree);
            let overlaid = OverlaidResolution {
                base: &base,
                earlier: earlier.as_ref().map(|earlier| &earlier.semantics),
            };
            let over_base = Followed {
                previous: Some(&base),
                overlaid: Some((overlaid, &changed)),
                ..limited
            };
            let built = reaching_project(&manifests, &tree, revision, over_base);
            let replay = built.static_replay().expect("a record");
            for path in &built.static_resolution.placed_again {
                let (held, settled) = replay.passes_over(path);
                without_first += usize::from(settled.contains(&0));
                with_some += usize::from(!held.is_empty() && !settled.is_empty());
            }
            let from_nothing = reaching_project(&manifests, &tree, revision, cold);
            let files = tree.values().collect::<Vec<_>>();
            let overlay = compared_with_cold(
                built,
                (files.as_slice(), &changed),
                (&base, &from_nothing),
                &step,
            );
            earlier = Some(overlay);
            if number % EDITS_FOLDED == 0 {
                let after_base = Followed {
                    previous: Some(&base),
                    ..limited
                };
                let folded = reaching_project(&manifests, &tree, revision, after_base);
                assert_same_uses(&folded, &from_nothing);
                let (stated, expected) = (static_outputs(&folded), static_outputs(&from_nothing));
                assert_eq!(stated, expected, "{step}, folded");
                base = folded;
                base_tree = tree.clone();
                earlier = None;
            }
        }
    }
    assert!(
        without_first > 0 && with_some > 0,
        "{without_first} and {with_some} files"
    );
}

/// The files of [`reaching_tree`] that read nothing of the others.
const OTHERS: usize = 20;

/// The files of a project that reach each other in different ways, beside many that read
/// nothing of those.
fn reaching_tree() -> Tree {
    const CALLS: usize = 12;
    const FILES: [(&str, &str); 19] = [
        ("common.cjs", "function make() {}\nexports.make = make;\n"),
        (
            "common_user.cjs",
            "const { make } = require('./common.cjs');\nfunction makes() { make(); }\n",
        ),
        ("folder/index.ts", "export function open() {}\n"),
        ("folder/inner.ts", "export function open() {}\n"),
        (
            "index.ts",
            "export * from './left';\nexport { right } from './right';\n",
        ),
        ("left.ts", "export function leaf() {}\n"),
        ("lib/tool.ts", "export function tool() {}\n"),
        (
            "opener.ts",
            "import { open } from './folder';\nexport function opens() { open(); }\n",
        ),
        (
            "private.ts",
            "import { tool } from '#tool';\nexport function uses() { tool(); }\n",
        ),
        ("right.ts", "export function right() {}\n"),
        (
            "shape.ts",
            "export function area(shape: Shape) { return shape.first; }\n",
        ),
        ("shape_a.d.ts", "interface Shape { first: number; }\n"),
        ("src/tool.ts", "export function tool() {}\n"),
        ("star_a.ts", "export function one() {}\n"),
        ("star_b.ts", "export function two() {}\n"),
        (
            "star_user.ts",
            "import { one } from './stars';\nexport function ones() { one(); }\n",
        ),
        (
            "stars.ts",
            "export * from './star_a';\nexport * from './star_b';\n",
        ),
        (
            "user.ts",
            "import { leaf, right } from './index';\nexport function run() { leaf(); right(); }\n",
        ),
        (
            "waits.ts",
            "import { late } from './late';\nexport function waits() { late(); }\n",
        ),
    ];
    let others = (0..OTHERS).map(|number| {
        let next = (number + 1) % OTHERS;
        let names = (0..CALLS)
            .map(|call| format!("run{call} as next{call}"))
            .collect::<Vec<_>>()
            .join(", ");
        let calls = (0..CALLS)
            .map(|call| format!("export function run{call}() {{ next{call}(); }}\n"))
            .collect::<Vec<_>>()
            .concat();
        let text = format!("import {{ {names} }} from './o{next}';\n{calls}");
        (format!("other/o{number}.ts"), text)
    });
    FILES
        .into_iter()
        .map(|(path, text)| (path.to_owned(), text.to_owned()))
        .chain(others)
        .map(|(path, text)| {
            let file = source_file(&path, &text);
            (path, file)
        })
        .collect()
}

/// The manifests of [`reaching_tree`].
const REACHING_MANIFESTS: [(&str, &str); 4] = [
    ("folder/package.json", "{}"),
    (
        "package.json",
        r##"{"name":"app","version":"1.0.0","type":"module","imports":{"#tool":"./src/tool.ts"}}"##,
    ),
    (
        "tsconfig.base.json",
        r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#,
    ),
    ("tsconfig.json", r#"{"extends":"./tsconfig.base.json"}"#),
];

/// An edit of [`reaching_tree`] that concerns files which do not hold it.
struct ReachingEdit {
    name: &'static str,
    path: &'static str,
    /// The text at the path from now on; `None` for a file that goes.
    text: Option<&'static str>,
    /// Another file whose uses have other targets after the edit. `None` where every other
    /// file keeps its own.
    reader: Option<&'static str>,
    /// How many files it may resolve.
    resolved_max: usize,
}

/// The edited file, two it concerns, and one that goes through all files.
const FEW: usize = 4;

const REACHING_EDITS: [ReachingEdit; 12] = [
    ReachingEdit {
        name: "a new file an import waits for",
        path: "late.ts",
        text: Some("export function late() {}\n"),
        reader: Some("waits.ts"),
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "a new file that comes before a folder",
        path: "folder.ts",
        text: Some("export function open() {}\n"),
        reader: Some("opener.ts"),
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "a second file for one module path",
        path: "left.tsx",
        text: Some("export function leaf() {}\n"),
        reader: Some("user.ts"),
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "a removed file",
        path: "right.ts",
        text: None,
        reader: Some("user.ts"),
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "another name behind two exports",
        path: "left.ts",
        text: Some("export function other() {}\n"),
        reader: Some("user.ts"),
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "a name that hides one behind a star",
        path: "index.ts",
        text: Some(
            "export * from './left';\nexport { right } from './right';\n\
             export function leaf() {}\n",
        ),
        reader: Some("user.ts"),
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "a second declaration of one type",
        path: "shape_b.d.ts",
        text: Some("interface Shape { second: number; }\n"),
        reader: None,
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "one name behind two stars",
        path: "star_b.ts",
        text: Some("export function one() {}\nexport function two() {}\n"),
        reader: Some("star_user.ts"),
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "another name of a CommonJS module",
        path: "common.cjs",
        text: Some("function make() {}\nexports.other = make;\n"),
        reader: Some("common_user.cjs"),
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "another target of a private import",
        path: "package.json",
        text: Some(
            r##"{"name":"app","version":"1.0.0","type":"module","imports":{"#tool":"./lib/tool.ts"}}"##,
        ),
        reader: Some("private.ts"),
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "another entry of a folder",
        path: "folder/package.json",
        text: Some(r#"{"main":"./inner.ts"}"#),
        reader: Some("opener.ts"),
        resolved_max: FEW,
    },
    ReachingEdit {
        name: "another module resolution in an extended configuration",
        path: "tsconfig.base.json",
        text: Some(r#"{"compilerOptions":{"moduleResolution":"nodenext"}}"#),
        reader: Some("opener.ts"),
        resolved_max: usize::MAX,
    },
];

/// What the file at `path` uses and the file that declares it, in the order `view` states it.
fn targets_used_in<'view>(
    view: &'view WorkspaceSemantics,
    path: &str,
) -> Vec<(
    &'view rift_provider::NormalizedTarget,
    Option<&'view rift_core::SourceUnitId>,
)> {
    view.static_occurrences()
        .filter(|row| row.binding.unit().key().as_str() == path)
        .map(|row| {
            let declared = row.target_binding.as_ref();
            (
                &row.target,
                declared.map(rift_core::DeclarationBinding::unit),
            )
        })
        .collect()
}

fn reaching_project(
    manifests: &[(ProjectPath, String)],
    tree: &Tree,
    revision: u64,
    followed: Followed<'_>,
) -> WorkspaceSemantics {
    let metadata = manifests
        .iter()
        .map(|(path, text)| PackageSource::new(path, text))
        .collect::<Vec<_>>();
    let files = tree.values().collect::<Vec<_>>();
    project_following(&files, &metadata, revision, followed)
}

/// With room for the records of only a part of the files, an edit still resolves only those it
/// concerns, whether their records are held or not. So does the next one, and each tree equals
/// its build from nothing, laid over the base and built whole.
#[test]
fn an_edit_resolves_only_the_files_it_concerns_when_most_records_have_no_room() {
    const NEXT: &str = "other/o0.ts";
    let manifests = REACHING_MANIFESTS
        .map(|(path, text)| (ProjectPath::new(path).expect("a path"), text.to_owned()));
    let cold = Followed {
        previous: None,
        prepared: None,
        overlaid: None,
        room: None,
    };

    let base_tree = reaching_tree();
    let ample = reaching_project(&manifests, &base_tree, 1, cold);
    let (passes, answers, others) = ample.static_replay().expect("a record").charges();
    let room = Some(others + answers + passes / 2);
    let base = reaching_project(&manifests, &base_tree, 1, Followed { room, ..cold });
    let replay = base.static_replay().expect("a record");
    let (held, settled) = (replay.held_passes(), replay.settled_passes());
    assert!(held < base_tree.len() * 3 / 4, "{held} records have room");
    assert!(
        held + settled + 1 >= base_tree.len(),
        "{held} and {settled}"
    );

    for edit in REACHING_EDITS {
        let ReachingEdit {
            name, path, text, ..
        } = edit;
        let mut manifests = manifests.clone();
        let mut tree = base_tree.clone();
        let edited = ProjectPath::new(path).expect("a path");
        let manifest = manifests.iter_mut().find(|(held, _)| *held == edited);
        match (manifest, text) {
            (Some((_, held)), Some(text)) => text.clone_into(held),
            (None, Some(text)) => drop(tree.insert(path.to_owned(), source_file(path, text))),
            (_, None) => drop(tree.remove(path)),
        }
        let mut earlier: Option<OverlaidProject> = None;
        for (step, revision) in [(name, 2), ("the next edit", 3)] {
            if revision == 3 {
                let next = tree[NEXT]
                    .source()
                    .replacen("next0();", "next0(); next1();", 1);
                tree.insert(NEXT.to_owned(), source_file(NEXT, &next));
            }
            let step = format!("{name}: {step}");
            let mut changed = differing_files(&tree, &base_tree);
            changed.insert(edited.clone());
            let overlaid = OverlaidResolution {
                base: &base,
                earlier: earlier.as_ref().map(|earlier| &earlier.semantics),
            };
            let over_base = Followed {
                previous: Some(&base),
                prepared: None,
                overlaid: Some((overlaid, &changed)),
                room,
            };
            let built = reaching_project(&manifests, &tree, revision, over_base);
            let resolved = built.static_replay().expect("a record").recomputed;
            assert!(
                resolved <= edit.resolved_max,
                "{step}: {resolved} files resolved"
            );

            let from_nothing = reaching_project(&manifests, &tree, revision, cold);
            if let Some(reader) = edit.reader {
                assert_ne!(
                    targets_used_in(&from_nothing, reader),
                    targets_used_in(&base, reader),
                    "{step}: {reader}"
                );
            }
            let whole = Followed {
                previous: Some(&base),
                room,
                ..cold
            };
            let whole = reaching_project(&manifests, &tree, revision, whole);
            assert_same_uses(&whole, &from_nothing);
            assert_eq!(
                static_outputs(&whole),
                static_outputs(&from_nothing),
                "{step}"
            );

            let files = tree.values().collect::<Vec<_>>();
            let overlay = compared_with_cold(
                built,
                (files.as_slice(), &changed),
                (&base, &from_nothing),
                &step,
            );
            earlier = Some(overlay);
        }
    }
}

/// Rust answers lie at the positions of their questions. So a publication that forgets
/// questions last of all has to forget their answers too, or the next edit is compared with
/// the answers to other questions. This goes through the budgets from no room for any pass
/// to room for all of them.
#[test]
fn rust_answers_stay_beside_their_questions_at_every_budget() {
    const STEPS: usize = 48;
    /// Up to here every step counts, since with little room the questions go too. Above it
    /// every third one does.
    const CLOSE_STEPS: usize = 12;
    const EDITED: &str = "src/f3.rs";
    let mut manifests = REACHING_MANIFESTS
        .map(|(path, text)| (ProjectPath::new(path).expect("a path"), text.to_owned()))
        .to_vec();
    manifests.push((
        ProjectPath::new("Cargo.toml").expect("a path"),
        "[package]\nname = 'app'\nversion = '0.1.0'\n".to_owned(),
    ));
    let mut tree = reaching_tree();
    let modules = (0..8).map(|file| format!("pub mod f{file};\n"));
    tree.insert(
        "src/lib.rs".to_owned(),
        source_file("src/lib.rs", &modules.collect::<String>()),
    );
    for file in 0..8 {
        let next = (file + 1) % 8;
        let path = format!("src/f{file}.rs");
        // Nothing declares `late` yet.
        let text = format!(
            "use crate::f{next}::late;\npub fn run() {{ crate::f{next}::run(); late(); }}\n"
        );
        let held = source_file(&path, &text);
        tree.insert(path, held);
    }
    let mut edited = tree.clone();
    let text = format!("{}pub fn late() {{}}\n", tree[EDITED].source());
    edited.insert(EDITED.to_owned(), source_file(EDITED, &text));

    let cold = Followed {
        previous: None,
        prepared: None,
        overlaid: None,
        room: None,
    };
    let ample = reaching_project(&manifests, &tree, 1, cold);
    let (passes, answers, others) = ample.static_replay().expect("a record").charges();
    let expected = static_outputs(&reaching_project(&manifests, &edited, 2, cold));
    for step in (0..CLOSE_STEPS).chain((CLOSE_STEPS..=STEPS).step_by(3)) {
        let room = others + (answers + passes) * step / STEPS;
        let limited = Followed {
            room: Some(room),
            ..cold
        };
        let base = reaching_project(&manifests, &tree, 1, limited);
        let replay = base.static_replay().expect("a record");
        assert!(replay.answers_what_it_asks(), "{step}: the first build");
        let following = Followed {
            previous: Some(&base),
            ..limited
        };
        let whole = reaching_project(&manifests, &edited, 2, following);
        let replay = whole.static_replay().expect("a record");
        assert!(replay.answers_what_it_asks(), "{step}: the edit");
        assert_eq!(static_outputs(&whole), expected, "{step}");
    }
}

/// A path and the text there from now on; `None` for a file that goes.
type FileEdit = (&'static str, Option<&'static str>);

/// Edits that concern the readers of a file they do not hold, while a reader has no record.
struct ReaderCase {
    name: &'static str,
    /// The files before the first edit, but for the readers.
    files: &'static [(&'static str, &'static str)],
    /// The path and the text of each reader; `NUMBER` in them is its number.
    reader: (&'static str, &'static str),
    /// Edits laid on each other. Each names what it does and writes files, or removes those
    /// without a text, and gives the uses of the readers other targets.
    edits: &'static [(&'static str, &'static [FileEdit])],
}

/// The calls each reader makes to a function of its own beside what it reads. Records of
/// different size give way at different budgets.
const READER_CALLS: [usize; 3] = [0, 6, 24];

fn extension_of(path: &str) -> &str {
    path.rsplit_once('.').expect("an extension").1
}

/// One state of the files of a [`ReaderCase`].
struct ReaderState {
    step: String,
    tree: Tree,
    manifests: Vec<(ProjectPath, String)>,
}

impl ReaderState {
    fn new(step: String, texts: &std::collections::BTreeMap<String, String>) -> Self {
        let is_manifest = |path: &str| matches!(extension_of(path), "json" | "toml");
        let (manifests, files): (Vec<_>, Vec<_>) =
            texts.iter().partition(|(path, _)| is_manifest(path));
        let manifests = manifests.into_iter().map(|(path, text)| {
            let path = ProjectPath::new(path.as_str()).expect("a path");
            (path, text.clone())
        });
        let tree = files.into_iter().map(|(path, text)| {
            let file = source_file(path, text);
            (path.clone(), file)
        });
        Self {
            step,
            tree: tree.collect(),
            manifests: manifests.collect(),
        }
    }

    fn differing(&self, base: &Self) -> std::collections::BTreeSet<ProjectPath> {
        let mut differing = differing_files(&self.tree, &base.tree);
        let manifests = self.manifests.iter().zip(&base.manifests);
        differing.extend(
            manifests
                .filter(|(present, held)| present != held)
                .map(|(present, _)| present.0.clone()),
        );
        differing
    }
}

impl ReaderCase {
    fn readers() -> std::ops::Range<usize> {
        0..READER_CALLS.len()
    }

    fn reader_path(&self, number: usize) -> String {
        self.reader.0.replace("NUMBER", &number.to_string())
    }

    /// `text` with a function that calls another of the same file `calls` times.
    fn with_calls(path: &str, text: &str, calls: usize) -> String {
        let keyword = match extension_of(path) {
            "py" => {
                let calls = "    near()\n".repeat(calls);
                return format!(
                    "{text}\n\ndef near():\n    return 1\n\n\ndef busy():\n    near()\n{calls}"
                );
            }
            "rs" => "fn",
            _ => "function",
        };
        let calls = "    near();\n".repeat(calls);
        format!("{text}{keyword} near() {{}}\n{keyword} busy() {{\n    near();\n{calls}}}\n")
    }

    /// The files before the first edit, then after each edit, each time followed by an edit
    /// of a file that reads nothing of the others.
    fn states(&self) -> Vec<ReaderState> {
        const BESIDE: usize = 3;
        const CALLS: usize = 16;
        let modules = Self::readers()
            .map(|number| format!("pub mod u{number};\n"))
            .chain((0..BESIDE).map(|number| format!("pub mod beside{number};\n")))
            .collect::<String>();
        let filled = |text: &str| text.replace("MODULES", &modules);
        let mut texts = self
            .files
            .iter()
            .map(|(path, text)| ((*path).to_owned(), filled(text)))
            .collect::<std::collections::BTreeMap<_, _>>();
        for (number, calls) in READER_CALLS.into_iter().enumerate() {
            let path = self.reader_path(number);
            let text = self.reader.1.replace("NUMBER", &number.to_string());
            texts.insert(path.clone(), Self::with_calls(&path, &text, calls));
        }
        let beside = |number: usize| self.reader_path(number).replace('u', "beside");
        for number in 0..BESIDE {
            let path = beside(number);
            let text = Self::with_calls(&path, "", CALLS + number);
            texts.insert(path, text);
        }
        let mut states = vec![ReaderState::new(self.name.to_owned(), &texts)];
        for (index, (step, files)) in self.edits.iter().enumerate() {
            for (path, text) in *files {
                match text {
                    Some(text) => drop(texts.insert((*path).to_owned(), filled(text))),
                    None => drop(texts.remove(*path)),
                }
            }
            let step = format!("{}: {step}", self.name);
            states.push(ReaderState::new(step.clone(), &texts));
            let path = beside(0);
            let text = Self::with_calls(&path, "", CALLS + BESIDE + index);
            texts.insert(path, text);
            states.push(ReaderState::new(format!("{step}, the next edit"), &texts));
        }
        states
    }

    /// The edits that change no target in a reader, by the builds from nothing: they would
    /// prove nothing. The edits beside the readers change none.
    fn idle_edits(&self, states: &[ReaderState], cold: &[WorkspaceSemantics]) -> Vec<String> {
        let mut idle = Vec::new();
        for number in Self::readers() {
            let path = self.reader_path(number);
            let targets = cold.iter().map(|view| targets_used_in(view, &path));
            let targets = targets.collect::<Vec<_>>();
            for (index, pair) in targets.windows(2).enumerate() {
                let is_same = pair[0] == pair[1];
                let step = &states[index + 1].step;
                if index % 2 == 0 && is_same {
                    idle.push(format!("{step}: {path}"));
                }
                assert!(index % 2 == 0 || is_same, "{step}: {path}");
            }
        }
        idle
    }

    /// The passes over the readers with a record in `view`, and those with a short list.
    fn passes(
        &self,
        view: &WorkspaceSemantics,
    ) -> (
        std::collections::BTreeSet<usize>,
        std::collections::BTreeSet<usize>,
    ) {
        let replay = view.static_replay().expect("a record");
        let passes = Self::readers().map(|number| {
            let path = ProjectPath::new(self.reader_path(number)).expect("a path");
            replay.passes_over(&path)
        });
        let (held, settled): (Vec<_>, Vec<_>) = passes.unzip();
        let all = |passes: Vec<Vec<usize>>| passes.into_iter().flatten().collect();
        (all(held), all(settled))
    }
}

/// Lays every state after the first over `base`, the build of the first at `revision`, each
/// with the record of the one before it, and builds it whole after the one before it. Both
/// equal the build from nothing.
fn assert_states_follow(
    states: &[ReaderState],
    cold: &[WorkspaceSemantics],
    (base, revision): (&WorkspaceSemantics, u64),
    room: Option<usize>,
) {
    let mut earlier: Option<OverlaidProject> = None;
    let mut whole: Option<WorkspaceSemantics> = None;
    for ((state, cold), revision) in states.iter().zip(cold).zip(revision..).skip(1) {
        let step = format!("{}, {room:?}", state.step);
        let changed = state.differing(&states[0]);
        let overlaid = OverlaidResolution {
            base,
            earlier: earlier.as_ref().map(|earlier| &earlier.semantics),
        };
        let over_base = Followed {
            previous: Some(base),
            prepared: None,
            overlaid: Some((overlaid, &changed)),
            room,
        };
        let built = reaching_project(&state.manifests, &state.tree, revision, over_base);
        let files = state.tree.values().collect::<Vec<_>>();
        let overlay = compared_with_cold(built, (files.as_slice(), &changed), (base, cold), &step);
        earlier = Some(overlay);

        let after = Followed {
            previous: Some(whole.as_ref().unwrap_or(base)),
            prepared: None,
            overlaid: None,
            room,
        };
        let built = reaching_project(&state.manifests, &state.tree, revision, after);
        assert_eq!(static_outputs(&built), static_outputs(cold), "{step}");
        whole = Some(built);
    }
}

/// Runs the edits of each case at budgets where a reader keeps just the short list of what
/// it asked. Every pass a reader has goes without a record in one of them.
///
/// A reader that an edit concerns can have a record afterwards. So the edits start again from
/// a base before each of them, and none meets only readers with a record.
fn assert_short_lists_miss_no_edit(cases: &[ReaderCase]) {
    const BUDGETS: usize = 16;
    let from_nothing = Followed {
        previous: None,
        prepared: None,
        overlaid: None,
        room: None,
    };
    let mut idle = Vec::new();
    for case in cases {
        let states = case.states();
        let cold = states
            .iter()
            .zip(1..)
            .map(|(state, revision)| {
                reaching_project(&state.manifests, &state.tree, revision, from_nothing)
            })
            .collect::<Vec<_>>();
        idle.extend(case.idle_edits(&states, &cold));

        for (first, revision) in (0..states.len() - 1).step_by(2).zip((1..).step_by(2)) {
            let (states, cold) = (&states[first..], &cold[first..]);
            let step = &states[1].step;
            let (passes, answers, others) = cold[0].static_replay().expect("a record").charges();
            let (mut missing, _) = case.passes(&cold[0]);
            assert!(!missing.is_empty(), "{step}: no reader has a record");
            for budget in (0..BUDGETS).rev() {
                let room = Some(others + answers + passes * budget / BUDGETS);
                let limited = Followed {
                    room,
                    ..from_nothing
                };
                let base =
                    reaching_project(&states[0].manifests, &states[0].tree, revision, limited);
                let (_, settled) = case.passes(&base);
                if settled.is_disjoint(&missing) {
                    continue;
                }
                missing.retain(|pass| !settled.contains(pass));
                assert_states_follow(states, cold, (&base, revision), room);
                if missing.is_empty() {
                    break;
                }
            }
            assert!(
                missing.is_empty(),
                "{step}: passes {missing:?} keep a short list at no budget"
            );
        }
    }
    assert!(idle.is_empty(), "edits that concern no reader: {idle:#?}");
}

const JAVASCRIPT_CASES: [ReaderCase; 3] = {
    const MODULE: &str = r#"{"name":"app","version":"1.0.0","type":"module"}"#;
    [
        ReaderCase {
            name: "a TypeScript file beside a JavaScript file",
            files: &[
                ("m.js", "export function pick() {}\n"),
                ("package.json", MODULE),
            ],
            reader: (
                "uNUMBER.ts",
                "import { pick } from './m';\nexport function runNUMBER() { pick(); }\n",
            ),
            edits: &[
                (
                    "it appears",
                    &[(
                        "m.ts",
                        Some("export function pick() {}\nexport function more() {}\n"),
                    )],
                ),
                ("it goes", &[("m.ts", None)]),
            ],
        },
        ReaderCase {
            name: "a CommonJS module",
            files: &[
                ("c.cjs", "exports.run = function run() {};\n"),
                ("d.cjs", "exports.run = function run() {};\n"),
                ("package.json", MODULE),
            ],
            reader: (
                "uNUMBER.cjs",
                "const c = require('./c.cjs');\nfunction runNUMBER() { c.run(); }\n",
            ),
            edits: &[
                (
                    "it hands on another file",
                    &[("c.cjs", Some("module.exports = require('./d.cjs');\n"))],
                ),
                (
                    "it loses the name",
                    &[("c.cjs", Some("exports.other = function other() {};\n"))],
                ),
            ],
        },
        ReaderCase {
            name: "a class between base and user",
            files: &[
                (
                    "base.ts",
                    "import { Far } from './far';\nexport class Base extends Far {}\n",
                ),
                ("far.ts", "export class Far { go() {} }\n"),
                (
                    "own.ts",
                    "import { Base } from './base';\nexport class Own extends Base {}\n",
                ),
                ("package.json", MODULE),
            ],
            reader: (
                "uNUMBER.ts",
                "import { Own } from './own';\n\
                 export function runNUMBER() { new Own().go(); }\n",
            ),
            edits: &[
                (
                    "it gains the method",
                    &[(
                        "base.ts",
                        Some(
                            "import { Far } from './far';\n\
                             export class Base extends Far { go() {} }\n",
                        ),
                    )],
                ),
                (
                    "it loses the method",
                    &[(
                        "base.ts",
                        Some("import { Far } from './far';\nexport class Base extends Far {}\n"),
                    )],
                ),
            ],
        },
    ]
};

#[test]
fn javascript_readers_with_a_short_list_meet_every_edit() {
    assert_short_lists_miss_no_edit(&JAVASCRIPT_CASES);
}

const PYTHON_CASES: [ReaderCase; 7] = {
    const PROJECT: &str = "[project]\nname = 'app'\nversion = '1.0.0'\n";
    const PICKS: &str = "def pick():\n    return 1\n";
    const OTHER: &str = "def other():\n    return 1\n";
    const PLAIN_BASE: &str = "from .far import Far\n\n\nclass Base(Far):\n    pass\n";
    [
        ReaderCase {
            name: "a star import",
            files: &[
                ("app/__init__.py", ""),
                ("app/a.py", PICKS),
                ("app/b.py", OTHER),
                ("pyproject.toml", PROJECT),
            ],
            reader: (
                "uNUMBER.py",
                "from app.a import *\nfrom app.b import *\n\n\n\
                 def runNUMBER():\n    return pick()\n",
            ),
            edits: &[
                (
                    "a second module gains the name",
                    &[("app/b.py", Some(PICKS))],
                ),
                (
                    "that module lists no name",
                    &[(
                        "app/b.py",
                        Some("def pick():\n    return 1\n\n\n__all__ = []\n"),
                    )],
                ),
                (
                    "the first module loses the name",
                    &[("app/a.py", Some("def gone():\n    return 1\n"))],
                ),
            ],
        },
        ReaderCase {
            name: "a package beside a module of its name",
            files: &[("app.py", PICKS), ("pyproject.toml", PROJECT)],
            reader: (
                "uNUMBER.py",
                "import app\n\n\ndef runNUMBER():\n    return app.pick()\n",
            ),
            edits: &[
                (
                    "it appears",
                    &[
                        ("app/__init__.py", Some("from .inner import pick\n")),
                        ("app/inner.py", Some(PICKS)),
                    ],
                ),
                (
                    "it goes",
                    &[("app/__init__.py", None), ("app/inner.py", None)],
                ),
            ],
        },
        ReaderCase {
            name: "a package that hands a name on",
            files: &[
                ("app/__init__.py", "from .a import pick\n"),
                ("app/a.py", PICKS),
                ("app/b.py", PICKS),
                ("pyproject.toml", PROJECT),
            ],
            reader: (
                "uNUMBER.py",
                "from app import pick\n\n\ndef runNUMBER():\n    return pick()\n",
            ),
            edits: &[
                (
                    "it takes the name of another module",
                    &[("app/__init__.py", Some("from .b import pick\n"))],
                ),
                ("it hands nothing on", &[("app/__init__.py", Some(""))]),
            ],
        },
        // A stub answers for the names its module does not state.
        ReaderCase {
            name: "a stub",
            files: &[
                ("app/__init__.py", ""),
                ("app/m.py", OTHER),
                ("pyproject.toml", PROJECT),
            ],
            reader: (
                "uNUMBER.py",
                "from app.m import pick\n\n\ndef runNUMBER():\n    return pick()\n",
            ),
            edits: &[
                (
                    "it appears",
                    &[("app/m.pyi", Some("def pick() -> int: ...\n"))],
                ),
                ("it goes", &[("app/m.pyi", None)]),
            ],
        },
        ReaderCase {
            name: "a name that hides a submodule",
            files: &[
                ("app/__init__.py", ""),
                (
                    "app/other.py",
                    "class Held:\n    def pick(self):\n        return 2\n",
                ),
                ("app/part.py", PICKS),
                ("pyproject.toml", PROJECT),
            ],
            reader: (
                "uNUMBER.py",
                "from app import part\n\n\ndef runNUMBER():\n    return part.pick()\n",
            ),
            edits: &[
                (
                    "it appears",
                    &[(
                        "app/__init__.py",
                        Some("from .other import Held\n\npart = Held()\n"),
                    )],
                ),
                ("it goes", &[("app/__init__.py", Some(""))]),
            ],
        },
        ReaderCase {
            name: "a class between base and user",
            files: &[
                ("app/__init__.py", ""),
                ("app/base.py", PLAIN_BASE),
                (
                    "app/far.py",
                    "class Far:\n    def pick(self):\n        return 1\n",
                ),
                ("pyproject.toml", PROJECT),
            ],
            reader: (
                "uNUMBER.py",
                "from app.base import Base\n\n\ndef runNUMBER():\n    return Base().pick()\n",
            ),
            edits: &[
                (
                    "it gains the method",
                    &[(
                        "app/base.py",
                        Some(
                            "from .far import Far\n\n\nclass Base(Far):\n    \
                             def pick(self):\n        return 2\n",
                        ),
                    )],
                ),
                ("it loses the method", &[("app/base.py", Some(PLAIN_BASE))]),
            ],
        },
        ReaderCase {
            name: "a file an import waits for",
            files: &[("app/__init__.py", ""), ("pyproject.toml", PROJECT)],
            reader: (
                "uNUMBER.py",
                "from app.late import pick\n\n\ndef runNUMBER():\n    return pick()\n",
            ),
            edits: &[
                ("it appears", &[("app/late.py", Some(PICKS))]),
                ("it goes", &[("app/late.py", None)]),
            ],
        },
    ]
};

#[test]
fn python_readers_with_a_short_list_meet_every_edit() {
    assert_short_lists_miss_no_edit(&PYTHON_CASES);
}

const RUST_CASES: [ReaderCase; 8] = {
    const APP: &str = "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n";
    const ADDS: &str = "impl crate::kind::Kind { pub fn go(&self) {} }\n";
    const IMPLEMENTS: &str = "impl crate::kind::Go for crate::kind::Kind { fn go(&self) {} }\n";
    const NOTHING: &str = "pub fn nothing() {}\n";
    const GO: &str = "pub fn go() {}\n";
    [
        ReaderCase {
            name: "a module",
            files: &[
                ("Cargo.toml", APP),
                ("src/lib.rs", "pub mod part;\nMODULES"),
                ("src/other.rs", GO),
                ("src/part.rs", GO),
            ],
            reader: (
                "src/uNUMBER.rs",
                "pub fn runNUMBER() { crate::part::go(); }\n",
            ),
            edits: &[
                (
                    "it stands in another file",
                    &[(
                        "src/lib.rs",
                        Some("#[path = \"other.rs\"]\npub mod part;\nMODULES"),
                    )],
                ),
                (
                    "it stands in its own file",
                    &[("src/lib.rs", Some("pub mod part;\nMODULES"))],
                ),
                (
                    "it loses the function",
                    &[("src/part.rs", Some("pub fn gone() {}\n"))],
                ),
            ],
        },
        ReaderCase {
            name: "an implementation in another file",
            files: &[
                ("Cargo.toml", APP),
                ("src/adds.rs", NOTHING),
                ("src/kind.rs", "pub struct Kind;\n"),
                ("src/lib.rs", "pub mod adds;\npub mod kind;\nMODULES"),
            ],
            reader: (
                "src/uNUMBER.rs",
                "pub fn runNUMBER(kind: crate::kind::Kind) { kind.go(); }\n",
            ),
            edits: &[
                ("it appears", &[("src/adds.rs", Some(ADDS))]),
                ("it goes", &[("src/adds.rs", Some(NOTHING))]),
            ],
        },
        ReaderCase {
            name: "a trait implementation in another file",
            files: &[
                ("Cargo.toml", APP),
                ("src/adds.rs", IMPLEMENTS),
                (
                    "src/kind.rs",
                    "pub struct Kind;\npub trait Go { fn go(&self) {} }\n",
                ),
                ("src/lib.rs", "pub mod adds;\npub mod kind;\nMODULES"),
            ],
            reader: (
                "src/uNUMBER.rs",
                "use crate::kind::Go;\n\
                 pub fn runNUMBER(kind: crate::kind::Kind) { kind.go(); }\n",
            ),
            edits: &[
                ("it goes", &[("src/adds.rs", Some(NOTHING))]),
                ("it appears", &[("src/adds.rs", Some(IMPLEMENTS))]),
            ],
        },
        ReaderCase {
            name: "a macro of the crate root",
            files: &[
                ("Cargo.toml", APP),
                (
                    "src/lib.rs",
                    "#[macro_export]\nmacro_rules! made { () => {} }\npub mod other;\nMODULES",
                ),
                ("src/other.rs", NOTHING),
            ],
            reader: (
                "src/uNUMBER.rs",
                "use crate::made;\npub fn runNUMBER() { made!(); }\n",
            ),
            edits: &[
                (
                    "it goes",
                    &[("src/lib.rs", Some("pub mod other;\nMODULES"))],
                ),
                (
                    "it appears",
                    &[(
                        "src/lib.rs",
                        Some(
                            "#[macro_export]\nmacro_rules! made { () => {} }\n\
                             pub mod other;\nMODULES",
                        ),
                    )],
                ),
            ],
        },
        ReaderCase {
            name: "an exported macro",
            files: &[
                ("Cargo.toml", APP),
                ("src/lib.rs", "#[macro_use]\npub mod macros;\nMODULES"),
                (
                    "src/macros.rs",
                    "#[macro_export]\nmacro_rules! made { () => {} }\n",
                ),
            ],
            reader: ("src/uNUMBER.rs", "pub fn runNUMBER() { crate::made!(); }\n"),
            edits: &[
                (
                    "it has another name",
                    &[(
                        "src/macros.rs",
                        Some("#[macro_export]\nmacro_rules! other { () => {} }\n"),
                    )],
                ),
                (
                    "it has its name again",
                    &[(
                        "src/macros.rs",
                        Some("#[macro_export]\nmacro_rules! made { () => {} }\n"),
                    )],
                ),
            ],
        },
        ReaderCase {
            name: "a glob import",
            files: &[
                ("Cargo.toml", APP),
                ("src/all.rs", "pub use crate::near::*;\n"),
                ("src/lib.rs", "pub mod all;\npub mod near;\nMODULES"),
                ("src/near.rs", GO),
            ],
            reader: (
                "src/uNUMBER.rs",
                "use crate::all::*;\npub fn runNUMBER() { go(); }\n",
            ),
            edits: &[
                (
                    "a name hides the one it brings",
                    &[(
                        "src/all.rs",
                        Some("pub use crate::near::*;\npub fn go() {}\n"),
                    )],
                ),
                (
                    "the name goes",
                    &[("src/all.rs", Some("pub use crate::near::*;\n"))],
                ),
                ("the one it brings goes", &[("src/near.rs", Some(NOTHING))]),
            ],
        },
        ReaderCase {
            name: "the type a function returns",
            files: &[
                ("Cargo.toml", APP),
                (
                    "src/lib.rs",
                    "pub mod make;\npub mod one;\npub mod two;\nMODULES",
                ),
                (
                    "src/make.rs",
                    "pub fn make() -> crate::one::One { todo!() }\n",
                ),
                (
                    "src/one.rs",
                    "pub struct One;\nimpl One { pub fn go(&self) {} }\n",
                ),
                (
                    "src/two.rs",
                    "pub struct Two;\nimpl Two { pub fn go(&self) {} }\n",
                ),
            ],
            reader: (
                "src/uNUMBER.rs",
                "pub fn runNUMBER() { crate::make::make().go(); }\n",
            ),
            edits: &[
                (
                    "it is another",
                    &[(
                        "src/make.rs",
                        Some("pub fn make() -> crate::two::Two { todo!() }\n"),
                    )],
                ),
                (
                    "it is the first again",
                    &[(
                        "src/make.rs",
                        Some("pub fn make() -> crate::one::One { todo!() }\n"),
                    )],
                ),
            ],
        },
        ReaderCase {
            name: "the root file of the crate",
            files: &[
                ("Cargo.toml", APP),
                ("src/lib.rs", "pub mod part;\nMODULES"),
                ("src/part.rs", GO),
                ("src/second.rs", "pub mod part { pub fn go() {} }\nMODULES"),
            ],
            reader: (
                "src/uNUMBER.rs",
                "pub fn runNUMBER() { crate::part::go(); }\n",
            ),
            edits: &[
                (
                    "the manifest names another",
                    &[(
                        "Cargo.toml",
                        Some(
                            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
                             [lib]\npath = 'src/second.rs'\n",
                        ),
                    )],
                ),
                ("the manifest names none", &[("Cargo.toml", Some(APP))]),
            ],
        },
    ]
};

// Every case stands in one of these ranges. Each range has one case of three edits or two cases
// of two, which take about the same number of builds.

#[test]
fn rust_readers_with_a_short_list_meet_every_edit_of_a_module() {
    assert_short_lists_miss_no_edit(&RUST_CASES[..1]);
}

#[test]
fn rust_readers_with_a_short_list_meet_every_edit_of_an_implementation() {
    assert_short_lists_miss_no_edit(&RUST_CASES[1..3]);
}

#[test]
fn rust_readers_with_a_short_list_meet_every_edit_of_a_macro() {
    assert_short_lists_miss_no_edit(&RUST_CASES[3..5]);
}

#[test]
fn rust_readers_with_a_short_list_meet_every_edit_of_a_glob_import() {
    assert_short_lists_miss_no_edit(&RUST_CASES[5..6]);
}

#[test]
fn rust_readers_with_a_short_list_meet_every_edit_of_a_returned_type_and_the_root_file() {
    assert_short_lists_miss_no_edit(&RUST_CASES[6..]);
}

#[test]
fn every_cargo_root_owns_its_top_level_items_and_inner_docs() {
    let manifest = ProjectPath::new("Cargo.toml").expect("path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname='beacon'\nversion='1.0.0'\nedition='2021'\n[lib]\nname='engine'\npath='src/root.rs'\n",
    )];
    let roots = [
        ("src/root.rs", "engine"),
        ("src/main.rs", "beacon"),
        ("tests/check.rs", "check"),
        ("examples/show.rs", "show"),
    ];
    let files = roots.map(|(path, _)| local_file(path, "//! Crate docs.\npub fn top() {}"));
    let view = project_with_metadata(&files.iter().collect::<Vec<_>>(), &metadata, 1, None);
    for (file, (_, name)) in files.iter().zip(roots) {
        let facts = view.placed_syntax(file);
        let root = facts
            .symbols()
            .iter()
            .find(|symbol| symbol.is_rust_library_root())
            .expect("crate root");
        assert_eq!(root.name, name);
        assert_eq!(root.documentation[0].text, "Crate docs.");
        assert_eq!(
            root.documentation_ranges,
            [rift_syntax::ByteRange { start: 0, end: 15 }]
        );
        let id = format!("rift://symbol/rust/{name}");
        assert!(view.static_uses().any(|used| {
            used.kind == rift_protocol::read::EdgeKind::Contains
            && used.owner.is_some_and(|owner| owner.as_str() == id)
            && matches!(used.target, rift_provider::NormalizedTarget::Symbol(target) if target.as_str() == format!("{id}#top"))
        }), "{name}");
    }
}

#[test]
fn a_local_crate_calls_a_method_written_inside_a_macro() {
    let manifest = ProjectPath::new("Cargo.toml").expect("path");
    let metadata = [PackageSource::new(
        &manifest,
        "[package]\nname='beacon'\nversion='1.0.0'\n",
    )];
    for (open, close, suffix) in [("", "", ""), ("pub mod inner {", "}", "/inner")] {
        let source = "macro_rules! pass { ($($it:item)*) => { $($it)* }; } OPEN pub struct Table; impl Table { pass! { pub fn spec(&self) { leaf() } } pub fn plain(&self) { self.spec(); } } pub fn leaf() {} CLOSE".replace("OPEN",open).replace("CLOSE",close);
        let file = local_file("src/lib.rs", &source);
        let view = project_with_metadata(&[&file], &metadata, 1, None);
        for (from, to) in [("Table/plain", "Table/spec"), ("Table/spec", "leaf")] {
            assert!(view.static_uses().any(|used| {
            used.kind == rift_protocol::read::EdgeKind::Calls
            && view.use_owner(&used).is_some_and(|owner| owner.as_str() == format!("rift://symbol/rust/beacon{suffix}#{from}"))
            && matches!(used.target, rift_provider::NormalizedTarget::Symbol(target) if target.as_str() == format!("rift://symbol/rust/beacon{suffix}#{to}"))
        }), "{from} -> {to}");
        }
    }
}

#[test]
fn a_rust_export_shortage_is_retried_after_a_body_edit() {
    let path = ProjectPath::new("Cargo.toml").expect("manifest path");
    let text = "[package]\nname='app'\nversion='1.0.0'\nedition='2021'\n";
    let key = crate::test_capture::static_key(text);
    let metadata = [PackageSource::new(&path, text).with_identity(&key)];
    for export in [
        "pub use crate::inner::Thing as Public;",
        "pub use crate::inner::*;",
    ] {
        let source = format!(
            "pub mod inner {{ pub struct Thing; }}\n{export}\npub fn run() -> u8 {{ 1 }}\n"
        );
        let before = source_file("src/lib.rs", &source);
        let first = crate::ResolutionBudget::new(1, || false)
            .enter(|| project_with_metadata(&[&before], &metadata, 1, None));
        assert!(first.has_limited_lookups(), "{export}");
        assert!(first.rust_module_cache.is_none());
        let after = source_file("src/lib.rs", &source.replace("{ 1 }", "{ 2 }"));
        let warm = project_with_metadata(&[&after], &metadata, 2, Some(&first));
        let cold = project_with_metadata(&[&after], &metadata, 2, None);
        assert!(!warm.has_limited_lookups());
        let recovered = rust_preparation(&warm).prepared();
        assert!(!recovered.exports.is_empty(), "{export}");
        assert_same_preparation(recovered, rust_preparation(&cold).prepared());
        assert_same_uses(&warm, &cold);
    }
}

#[test]
fn rust_module_target_survives_declaration_and_deferred_builds() {
    use crate::RustTarget;

    let root = local_file("src/lib.rs", "#[cfg(windows)] mod native;");
    let native = local_file("src/native.rs", "pub fn open() {}");
    let documents = [&root, &native];
    let sources = documents
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()));
    let language = rift_syntax::ShippedLanguage::Rust.language();
    let input = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        &sources,
        &[],
        &[],
        ExactPackageLimits::new(8, 65_536),
    )
    .expect("project");
    let windows = RustTarget::from_triple("x86_64-pc-windows-msvc").expect("Windows");
    for target in [Some(windows), RustTarget::host(), None] {
        let prepare = || {
            WorkspaceSemantics::prepare_captured_project_facts(
                input.with_rust_target(target),
                &documents,
                1,
            )
            .expect("captured modules")
        };
        let declarations = prepare().build_declarations(None).expect("declarations");
        let deferred = prepare().build_deferring_static(None).expect("deferred");
        let expected = target.map(RustTarget::triple);
        assert_eq!(
            [
                declarations.semantics.rust_target(),
                deferred.semantics.rust_target()
            ],
            [expected; 2]
        );
    }
}
