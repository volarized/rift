use std::sync::Arc;

use rift_core::ProjectPath;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_protocol::read::Language;
use rift_syntax::{SyntaxLimits, SyntaxSource, registry};

use crate::{
    ExactPackageLimits, IndexedFile, ModulePlacementInput, PackageSource, WorkspaceSemantics,
};

use crate::source::tests::captured_source;

mod python_replay;
mod rust_rows;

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
    source_file_with_key(path, text, crate::test_capture::static_digest(text))
}

fn source_file_with_key(
    path: &str,
    text: &str,
    fixture_file_key_1: rift_core::FileKey,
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
        syntax,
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
                .unwrap_or_else(|| crate::test_capture::digest(source.text()))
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
        ExactPackageLimits::new(64, 65_536),
    )
    .expect("captured context")
    .with_module_preparation_of(prepared);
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
        crate::test_capture::static_digest("another identity of the same bytes"),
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
            .document_anchors(&other, &selected)
            .is_none()
    );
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
        let fixture_file_key_1 = crate::test_capture::digest(&metadata);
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
    // The first macro call nested in a function body turns the library walk of the file
    // open: `module_traversal_is_closed` admits crate-level invocations only.
    assert_eq!(outcome("println!(\"x\");"), "source");
    assert_eq!(outcome("impl Third {}"), "source");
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
    format!(
        "{:?}",
        (
            view.static_occurrences().collect::<Vec<_>>(),
            &resolution.external,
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
    let metadata_keys = metadata.map(|source| crate::test_capture::digest(source.text()));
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

/// A module file of several crates states its items once for each. An edit of it, of another
/// file, and a crate that joins or leaves update these rows, and every step equals a cold
/// build. Tests compare the updated rows with freshly stated ones in every publication
/// (`StatedRows::check_update`).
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
        "pub fn alone() {}\n",
        "pub fn alone() {}\npub fn more() {}\n",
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
/// also where they found none before.
#[test]
fn a_declaration_edit_equals_a_cold_build() {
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

/// After an edit of a package manifest or of the compiler options only the files that asked
/// for what it changes are resolved again, and the result equals a build from nothing.
#[test]
fn a_package_edit_equals_a_cold_build_and_resolves_only_who_asked() {
    let kept = PACKAGE_FILES
        .iter()
        .map(|&(path, text)| source_file(path, text))
        .collect::<Vec<_>>();
    let files = kept.iter().collect::<Vec<_>>();
    let manifests = [
        ("package.json", ROOT_PACKAGE),
        ("packages/tool/package.json", TOOL_PACKAGE),
        ("tsconfig.json", PACKAGE_CONFIG),
    ]
    .map(|(path, text)| (ProjectPath::new(path).expect("manifest path"), text));
    for edit in PACKAGE_EDITS {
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
    // The file and the three that reach it.
    SourceEdit {
        name: "a body other files read",
        path: "src/leaf.ts",
        texts: [
            Some(LEAF_TEXT),
            Some("export function leaf() { return 1 + 1; }\nexport function extra() {}\n"),
        ],
        recomputed_max: 4,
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
        recomputed_max: 4,
    },
    SourceEdit {
        name: "a removed export",
        path: "src/leaf.ts",
        texts: [
            Some(LEAF_TEXT),
            Some("export function leaf() { return 1; }\n"),
        ],
        recomputed_max: 4,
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
    let every = base.static_occurrence_files().rows() + base.external_occurrence_files().rows();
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
    let overlay = base.answering(&std::collections::BTreeSet::from([answered]));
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
