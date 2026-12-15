use std::sync::Arc;

use rift_core::ProjectPath;
use rift_protocol::identity::{SymbolFqdn, SymbolNamespace};
use rift_protocol::read::Language;
use rift_syntax::{SyntaxLimits, SyntaxSource, registry};

use crate::{
    ExactPackageLimits, IndexedFile, ModulePlacementInput, PackageSource, WorkspaceSemantics,
};

fn source() -> IndexedFile {
    source_file("src/lib.rs", "pub fn start() {}")
}

fn source_file(path: &str, text: &str) -> IndexedFile {
    source_file_with_key(path, text, crate::test_capture::digest(text))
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
    project_with_edges(files, metadata, revision, previous, 64)
}

fn project_with_edges(
    files: &[&IndexedFile],
    metadata: &[PackageSource<'_>],
    revision: u64,
    previous: Option<&WorkspaceSemantics>,
    edges_max: usize,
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
        ExactPackageLimits::new(16, 32_768),
    )
    .expect("captured context");
    WorkspaceSemantics::prepare_captured_project_facts_after(input, files, revision, previous)
        .expect("captured admission")
        .build(edges_max, previous.map(WorkspaceSemantics::graph))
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
        view.edges().edges().any(|edge| {
            edge.kind() == rift_protocol::read::EdgeKind::Aliases
                && edge.from().as_str().ends_with("index.ts#forwarded")
                && edge.to().as_str().contains("target.ts")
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
        warm.edges().edges().collect::<Vec<_>>(),
        cold.edges().edges().collect::<Vec<_>>()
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
    assert_eq!(
        renamed.edges().edges().collect::<Vec<_>>(),
        cold_renamed.edges().edges().collect::<Vec<_>>()
    );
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
    assert!(
        first
            .definitions
            .as_ref()
            .expect("previous definitions")
            .shares_spans(
                next.definitions.as_ref().expect("current definitions"),
                &rift_core::SourceUnitId::for_project(stable.path()).expect("physical unit")
            )
    );
    assert_eq!(next.graph().records(), fresh.graph().records());
    assert_eq!(next.edges(), fresh.edges());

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
    .build(64, Some(fork.graph()))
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
                .expect("captured definition ranges")
                .shares_spans(
                    view.definitions
                        .as_ref()
                        .expect("captured definition ranges"),
                    current.placement.unit(),
                )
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
    assert_eq!(third.edges(), cold.edges());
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
    let metadata = [PackageSource::new(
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
    let view = WorkspaceSemantics::build_captured_project_facts(input, &files, 256, 7, None)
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
        assert!(view.static_edge_calls_complete(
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
    let target = rift_protocol::identity::SymbolFqdn::parse(
        "rift://symbol/stdlib/node/~/javascript/fs#readFileSync",
    )
    .expect("runtime identity");
    let usages = view
        .static_usages(&target)
        .map(|(binding, range, digest, role)| {
            let start = usize::try_from(range.start).expect("start");
            let end = usize::try_from(range.end).expect("end");
            assert_eq!(binding.unit().key().as_str(), "load.mjs");
            assert_eq!(digest, load.file_key().clone());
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
    let absent =
        rift_protocol::identity::SymbolFqdn::parse("rift://symbol/stdlib/node/~/javascript/fs")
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
    for (view, file, expected) in [
        (
            &original_view,
            &original,
            "rift://source?namespace=local&path=jobs.mjs",
        ),
        (
            &edited_view,
            &edited,
            "rift://source?namespace=local&path=tasks.mjs",
        ),
        (
            &cold_view,
            &edited,
            "rift://source?namespace=local&path=tasks.mjs",
        ),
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
        assert_eq!(&call.source_identity, file.file_key());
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
            .build_with_replay(64, None, &|path, context| {
                (path == caller.path() && row.0.as_ref() == context.as_ref())
                    .then(|| Arc::from(row.1.as_slice()))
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
    assert_eq!(restarted.edges(), cold.edges());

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
    assert_eq!(after.edges(), cold.edges());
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
            .build(16, captured.as_ref().map(WorkspaceSemantics::graph))
            .expect("captured semantics");
        let assembled = built
            .semantics
            .assembled("rift://declaration/rust/src/lib.rs/start")
            .expect("retained declaration");
        let expected = SymbolFqdn::new(
            owner.clone(),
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
    let context = [PackageSource::new(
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
        let built = WorkspaceSemantics::build_captured_project_facts(input, &[&file], 16, 7, None)
            .expect("current namespace");
        let assembled = built
            .semantics
            .assembled("rift://declaration/rust/src/lib.rs/start")
            .expect("declaration");
        let logical = SymbolFqdn::parse(assembled.identity().expect("canonical identity").as_str())
            .expect("shared codec");
        assert!(logical.matches_namespace(&owner));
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
            16,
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
    assert!(
        WorkspaceSemantics::build_captured_project_facts(input, &[&file], 16, 7, None).is_err()
    );
    let sources = [PackageSource::new(file.path(), file.source()).with_identity(file.file_key())];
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
        WorkspaceSemantics::build_captured_project_facts(input, &[&file, &file], 16, 7, None)
            .is_err()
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
    let aliases = view
        .edges()
        .edges()
        .filter(|edge| edge.kind() == rift_protocol::read::EdgeKind::Aliases)
        .collect::<Vec<_>>();
    assert_eq!(aliases.len(), 2);
    assert!(
        aliases
            .iter()
            .any(|edge| edge.from().as_str().ends_with("index.ts#leaf")
                && edge.to().as_str().ends_with("jobs.ts#leaf"))
    );
    assert!(
        aliases
            .iter()
            .any(|edge| edge.from().as_str().ends_with("index.ts#run")
                && edge.to().as_str().ends_with("job.ts#default"))
    );
    for alias in aliases {
        assert!(
            view.graph()
                .records()
                .iter()
                .any(|record| record.identity() == Some(alias.from()))
        );
    }
}

#[test]
fn captured_project_reexports_recheck_missing_targets_and_ambiguous_stars() {
    fn aliases(view: &WorkspaceSemantics) -> Vec<(String, String)> {
        view.edges()
            .edges()
            .filter(|edge| edge.kind() == rift_protocol::read::EdgeKind::Aliases)
            .map(|edge| {
                (
                    edge.from().as_str().to_owned(),
                    edge.to().as_str().to_owned(),
                )
            })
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
            .any(|(from, to)| from.ends_with("index.ts#added") && to.ends_with("second.ts#added"))
    );
    assert!(
        !edges
            .iter()
            .any(|(from, _)| from.ends_with("index.ts#kept"))
    );
    let changed = source_file("second.ts", "export function other() {}");
    let files = [&barrel, &first, &changed];
    let warm = static_project(&files, 3, Some(&warm));
    assert_eq!(aliases(&warm), aliases(&static_project(&files, 3, None)));
    assert!(
        aliases(&warm)
            .iter()
            .any(|(from, to)| from.ends_with("index.ts#kept") && to.ends_with("first.ts#kept"))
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
            resolution.exhausted,
            resolution.ended,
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

    // Small edge limits end the static pass on its work budget at different places.
    let mut carried_after_the_budget = 0;
    for edges_max in (1..=40).chain([64]) {
        let mut previous: Option<WorkspaceSemantics> = None;
        for (step, (files, crate_manifest, package_manifest)) in steps.iter().enumerate() {
            let metadata_keys = [*crate_manifest, *package_manifest, tsconfig_text]
                .map(crate::test_capture::static_digest);
            let metadata = [
                PackageSource::new(&cargo, crate_manifest).with_identity(&metadata_keys[0]),
                PackageSource::new(&package, package_manifest).with_identity(&metadata_keys[1]),
                PackageSource::new(&tsconfig, tsconfig_text).with_identity(&metadata_keys[2]),
            ];
            let revision = u64::try_from(step).expect("step") + 1;
            let at = format!("step {step} with {edges_max} edges");
            let warm = project_with_edges(files, &metadata, revision, previous.as_ref(), edges_max);
            let cold = project_with_edges(files, &metadata, revision, None, edges_max);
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
                warm.edges().edges().collect::<Vec<_>>(),
                cold.edges().edges().collect::<Vec<_>>(),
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
            carried_after_the_budget += usize::from(carried && warm.static_resolution.exhausted);
            if edges_max == 64 {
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
                // Only the ECMAScript edits leave every Rust input unchanged.
                assert_eq!(carried, (1..=4).contains(&step), "late Rust at {at}");
                assert_eq!(replay.built_rust_namespaces, !carried, "namespaces at {at}");
            }
            previous = Some(warm);
        }
    }
    // Some late Rust passes that ended on the budget repeat from the same work left.
    assert!(carried_after_the_budget > 0);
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
    let metadata = [PackageSource::new(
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
            .build(64, previous.map(WorkspaceSemantics::graph))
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
            warm.edges().edges().collect::<Vec<_>>(),
            cold.edges().edges().collect::<Vec<_>>(),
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
    assert_eq!(
        warm.edges().edges().collect::<Vec<_>>(),
        cold.edges().edges().collect::<Vec<_>>()
    );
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
fn carried_rust_namespaces_past_their_recorded_work_resolve_without_the_carry() {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::carried_rust_namespaces_past_their_recorded_work_resolve_without_the_carry"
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
    // `src/lib.rs` runs again and builds the namespaces, which cannot fit no work.
    let held = Arc::get_mut(
        first
            .static_resolution
            .replay
            .as_mut()
            .expect("captured replay"),
    )
    .expect("unshared replay");
    held.saturate_without("src/lib.rs");
    held.record_no_rust_namespace_work();
    let warm = project_with_metadata(&[&lib, &helper, &after], &metadata, 2, Some(&first));
    let cold = project_with_metadata(&[&lib, &helper, &after], &metadata, 2, None);
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_eq!(
        warm.edges().edges().collect::<Vec<_>>(),
        cold.edges().edges().collect::<Vec<_>>()
    );
    assert_eq!(static_outputs(&warm), static_outputs(&cold));
    assert!(
        static_outputs(&warm).contains("ready"),
        "resolved Rust calls"
    );
    let replay = warm
        .static_resolution
        .replay
        .as_deref()
        .expect("retained replay inputs");
    // The publication kept nothing of the earlier one.
    assert!(
        !replay.carries_rust_late_from(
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
    assert_eq!(
        warm.edges().edges().collect::<Vec<_>>(),
        cold.edges().edges().collect::<Vec<_>>()
    );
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
