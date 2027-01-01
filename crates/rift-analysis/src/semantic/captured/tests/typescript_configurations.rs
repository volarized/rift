//! Configuration publications retain parses and re-evaluate only changed module answers.

use super::*;

const LEFT: &str = "import { part } from 'tool'; export function run() { part(); }";
const DECLARATION: &str = "export function part() {}";

fn configuration_view(
    files: &[&IndexedFile],
    metadata: &[(&str, &str)],
    revision: u64,
    previous: Option<&WorkspaceSemantics>,
) -> WorkspaceSemantics {
    let captured = metadata
        .iter()
        .map(|(path, text)| {
            (
                ProjectPath::new(*path).expect("configuration path"),
                *text,
                crate::test_capture::static_key(text),
            )
        })
        .collect::<Vec<_>>();
    let sources = captured
        .iter()
        .map(|(path, text, key)| PackageSource::new(path, text).with_identity(key))
        .collect::<Vec<_>>();
    project_with_metadata(files, &sources, revision, previous)
}

fn same_publication(warm: &WorkspaceSemantics, cold: &WorkspaceSemantics) {
    assert_eq!(warm.graph().records(), cold.graph().records());
    assert_same_uses(warm, cold);
    assert_eq!(static_outputs(warm), static_outputs(cold));
}

/// The files that the calls in `view` reach.
fn reached(view: &WorkspaceSemantics) -> Vec<String> {
    let calls = view
        .static_occurrences()
        .filter(|used| used.role == rift_core::ReferenceRole::Call);
    let mut paths = calls
        .filter_map(|call| {
            Some(
                call.target_binding
                    .as_ref()?
                    .unit()
                    .key()
                    .as_str()
                    .to_owned(),
            )
        })
        .collect::<Vec<_>>();
    paths.sort_unstable();
    paths
}

#[test]
fn configuration_and_base_edits_equal_cold_builds_without_reparsing_siblings() {
    let kept = [
        source_file("left/main.ts", LEFT),
        source_file("left/first.ts", DECLARATION),
        source_file("left/second.ts", DECLARATION),
        source_file("right/main.ts", LEFT),
        source_file("right/part.ts", DECLARATION),
    ];
    let files = kept.iter().collect::<Vec<_>>();
    let base =
        r#"{"compilerOptions":{"moduleResolution":"bundler","paths":{"tool":["left/first"]}}}"#;
    let metadata = [
        ("base.json", base),
        ("left/tsconfig.json", r#"{"extends":"../base.json"}"#),
        (
            "right/tsconfig.json",
            r#"{"compilerOptions":{"moduleResolution":"bundler","paths":{"tool":["part"]}}}"#,
        ),
    ];
    crate::analyzer::module::typescript::CONFIG_PARSES.take();
    let first = configuration_view(&files, &metadata, 1, None);
    assert_eq!(crate::analyzer::module::typescript::CONFIG_PARSES.take(), 3);
    for (path, text, recomputed) in [
        (
            "base.json",
            r#"{"compilerOptions":{"moduleResolution":"bundler","paths":{"tool":["left/second"]}}}"#,
            1,
        ),
        (
            "left/tsconfig.json",
            r#"{"extends":"../base.json","compilerOptions":{"paths":{"tool":["second"]}}}"#,
            1,
        ),
        (
            "left/tsconfig.json",
            r#"{"extends":"../base.json","compilerOptions":{"strict":true}}"#,
            0,
        ),
        (
            "left/tsconfig.json",
            r#"{"extends":"../base.json","compilerOptions":{"paths":{"tool":["missing","first"]}}}"#,
            0,
        ),
    ] {
        let mut edited = metadata;
        edited
            .iter_mut()
            .find(|(name, _)| *name == path)
            .expect("edited configuration")
            .1 = text;
        crate::analyzer::module::typescript::CONFIG_PARSES.take();
        let warm = configuration_view(&files, &edited, 2, Some(&first));
        assert_eq!(
            crate::analyzer::module::typescript::CONFIG_PARSES.take(),
            1,
            "{path}"
        );
        same_publication(&warm, &configuration_view(&files, &edited, 2, None));
        let replay = warm.static_resolution.replay.as_deref().expect("replay");
        assert_eq!(files.len() - replay.reused, recomputed, "{path}");
        let reverted = configuration_view(&files, &metadata, 3, Some(&warm));
        same_publication(&reverted, &configuration_view(&files, &metadata, 3, None));
    }
    let edited = source_file(
        "left/main.ts",
        "import { part } from 'tool'; export function run() { part(); part(); }",
    );
    let source_files = [&edited, &kept[1], &kept[2], &kept[3], &kept[4]];
    crate::analyzer::module::typescript::CONFIG_PARSES.take();
    let warm = configuration_view(&source_files, &metadata, 2, Some(&first));
    assert_eq!(crate::analyzer::module::typescript::CONFIG_PARSES.take(), 0);
    same_publication(
        &warm,
        &configuration_view(&source_files, &metadata, 2, None),
    );
}

#[test]
fn adding_and_removing_a_missing_mapping_candidate_equals_a_cold_build() {
    let main = source_file("main.ts", LEFT);
    let fallback = source_file("fallback.ts", DECLARATION);
    let generated = source_file("generated.ts", DECLARATION);
    let metadata = [(
        "tsconfig.json",
        r#"{"compilerOptions":{"paths":{"tool":["generated","fallback"]}}}"#,
    )];
    let first = configuration_view(&[&main, &fallback], &metadata, 1, None);
    let added = configuration_view(&[&main, &fallback, &generated], &metadata, 2, Some(&first));
    same_publication(
        &added,
        &configuration_view(&[&main, &fallback, &generated], &metadata, 2, None),
    );
    let removed = configuration_view(&[&main, &fallback], &metadata, 3, Some(&added));
    same_publication(
        &removed,
        &configuration_view(&[&main, &fallback], &metadata, 3, None),
    );
}

#[test]
fn a_body_edit_of_a_shared_module_does_no_program_work() {
    let mut kept = (0..32)
        .map(|number| {
            source_file(
                &format!("user{number}.ts"),
                "import { part } from './part'; export function run() { part(); }",
            )
        })
        .collect::<Vec<_>>();
    kept.push(source_file("part.ts", DECLARATION));
    let files = kept.iter().collect::<Vec<_>>();
    for metadata in [
        vec![],
        vec![(
            "tsconfig.json",
            r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#,
        )],
    ] {
        let first = configuration_view(&files, &metadata, 1, None);
        let edited = source_file("part.ts", "export function part() { const value = 2; }");
        let mut current = files.clone();
        current[32] = &edited;
        crate::analyzer::module::typescript::PROGRAM_WORK.take();
        let warm = configuration_view(&current, &metadata, 2, Some(&first));
        assert_eq!(
            crate::analyzer::module::typescript::PROGRAM_WORK.take(),
            (0, 0, 0)
        );
        same_publication(&warm, &configuration_view(&current, &metadata, 2, None));
    }
}

#[test]
fn replay_compares_all_questions_when_the_overlay_base_moves() {
    let kept = [
        source_file("main.ts", LEFT),
        source_file("first.ts", DECLARATION),
        source_file("second.ts", DECLARATION),
        source_file("third.ts", DECLARATION),
    ];
    let files = kept.iter().collect::<Vec<_>>();
    let path = ProjectPath::new("tsconfig.json").expect("path");
    let text =
        |target: &str| format!(r#"{{"compilerOptions":{{"paths":{{"tool":["{target}"]}}}}}}"#);
    let (main_text, branch_text, moved_text) = (text("first"), text("second"), text("third"));
    let main_key = crate::test_capture::static_key(&main_text);
    let branch_key = crate::test_capture::static_key(&branch_text);
    let moved_key = crate::test_capture::static_key(&moved_text);
    let main_meta = [PackageSource::new(&path, &main_text).with_identity(&main_key)];
    let branch_meta = [PackageSource::new(&path, &branch_text).with_identity(&branch_key)];
    let moved_meta = [PackageSource::new(&path, &moved_text).with_identity(&moved_key)];
    let main = project_with_metadata(&files, &main_meta, 1, None);
    let changed = std::collections::BTreeSet::from([path.clone()]);
    let branch = project_following(
        &files,
        &branch_meta,
        2,
        Followed {
            previous: Some(&main),
            prepared: None,
            overlaid: Some((
                OverlaidResolution {
                    base: &main,
                    earlier: None,
                },
                &changed,
            )),
            room: None,
        },
    );
    let moved = project_with_metadata(&files, &moved_meta, 3, Some(&main));
    assert!(
        branch
            .typescript_resolution
            .changes_after(&moved.typescript_resolution)
            .is_none()
    );
    let rebuilt = project_following(
        &files,
        &branch_meta,
        4,
        Followed {
            previous: Some(&moved),
            prepared: Some(&branch),
            overlaid: Some((
                OverlaidResolution {
                    base: &moved,
                    earlier: Some(&branch),
                },
                &changed,
            )),
            room: None,
        },
    );
    let cold = project_with_metadata(&files, &branch_meta, 4, None);
    let overlay = compared_with_cold(rebuilt, (&files, &changed), (&moved, &cold), "moved base");
    assert!(static_outputs(&overlay.semantics).contains("second#part"));
}

#[test]
fn a_project_without_configuration_does_no_program_walk() {
    let files = [
        source_file(
            "main.ts",
            "import { part } from './part'; export function run() { part(); }",
        ),
        source_file("part.ts", DECLARATION),
    ];
    crate::analyzer::module::typescript::PROGRAM_WORK.take();
    let view = configuration_view(&[&files[0], &files[1]], &[], 1, None);
    assert_eq!(
        crate::analyzer::module::typescript::PROGRAM_WORK.take(),
        (0, 0, 0)
    );
    assert!(static_outputs(&view).contains("part#part"));
}

#[test]
fn recorded_mapping_answers_select_only_served_source_files() {
    let main = source_file("main.ts", LEFT);
    let part = source_file("tool.js", DECLARATION);
    let metadata = [
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"paths":{"tool":["tool"]}}}"#,
        ),
        ("tool.d.ts", "export declare function part(): void;"),
    ];
    let view = configuration_view(&[&main, &part], &metadata, 1, None);
    assert_eq!(
        view.typescript_resolution.mapped_answer("main.ts", "tool"),
        Some(Some("tool.js"))
    );
}

#[test]
fn a_ring_of_selected_projects_resolves_each_file_once() {
    let files = [
        source_file(
            "a/main.ts",
            "import { part as next } from 'next'; export function part() { next(); }",
        ),
        source_file(
            "b/main.ts",
            "import { part as next } from 'next'; export function part() { next(); }",
        ),
        source_file(
            "c/main.ts",
            "import { part as next } from 'next'; export function part() { next(); }",
        ),
    ];
    let metadata = [
        (
            "a/tsconfig.json",
            r#"{"compilerOptions":{"paths":{"next":["../b/main"]}}}"#,
        ),
        (
            "b/tsconfig.json",
            r#"{"compilerOptions":{"paths":{"next":["../c/main"]}}}"#,
        ),
        (
            "c/tsconfig.json",
            r#"{"compilerOptions":{"paths":{"next":["../a/main"]}}}"#,
        ),
    ];
    let refs = files.iter().collect::<Vec<_>>();
    crate::analyzer::module::typescript::PROGRAM_WORK.take();
    let first = configuration_view(&refs, &metadata, 1, None);
    assert_eq!(
        crate::analyzer::module::typescript::PROGRAM_WORK.take(),
        (1, 3, 3)
    );
    let outputs = static_outputs(&first);
    for (from, target) in [("a", "b"), ("b", "c"), ("c", "a")] {
        assert_eq!(
            first
                .typescript_resolution
                .mapped_answer(&format!("{from}/main.ts"), "next"),
            Some(Some(format!("{target}/main.ts").as_str()))
        );
        assert!(outputs.contains(&format!("{target}/main#part")));
    }
    let edited = source_file(
        "a/main.ts",
        "import { part } from './other'; export function run() { part(); }",
    );
    let current = [&edited, &files[1], &files[2]];
    crate::analyzer::module::typescript::PROGRAM_WORK.take();
    let warm = configuration_view(&current, &metadata, 2, Some(&first));
    assert_eq!(
        crate::analyzer::module::typescript::PROGRAM_WORK.take(),
        (1, 1, 1)
    );
    same_publication(&warm, &configuration_view(&current, &metadata, 2, None));
}

#[test]
fn an_imported_library_keeps_its_selected_configuration() {
    let files = [
        source_file(
            "app/main.ts",
            "import { run } from 'library'; export function start() { run(); }",
        ),
        source_file("lib/main.ts", LEFT),
        source_file("lib/part.ts", DECLARATION),
    ];
    let metadata = [
        (
            "app/tsconfig.json",
            r#"{"compilerOptions":{"paths":{"library":["../lib/main"],"tool":["wrong"]}}}"#,
        ),
        (
            "lib/tsconfig.json",
            r#"{"compilerOptions":{"paths":{"tool":["part"]}}}"#,
        ),
    ];
    let refs = files.iter().collect::<Vec<_>>();
    let view = configuration_view(&refs, &metadata, 1, None);
    assert_eq!(
        view.typescript_resolution
            .mapped_answer("lib/main.ts", "tool"),
        Some(Some("lib/part.ts"))
    );
    assert!(static_outputs(&view).contains("lib/part#part"));
}

#[test]
fn unselected_files_use_only_equal_referenced_path_options() {
    let files = [
        source_file("src/main.ts", LEFT),
        source_file("src/helper.ts", LEFT),
        source_file("src/part.ts", DECLARATION),
        source_file("other.ts", DECLARATION),
    ];
    let refs = files.iter().collect::<Vec<_>>();
    let root = r#"{"files":[],"references":[{"path":"./tsconfig.app.json"}],"compilerOptions":{"paths":{"tool":["src/part"]}}}"#;
    let metadata = [
        ("tsconfig.json", root),
        (
            "tsconfig.app.json",
            r#"{"extends":"./tsconfig.json","files":["src/main.ts"]}"#,
        ),
    ];
    let equal = configuration_view(&refs, &metadata, 1, None);
    assert_eq!(
        equal
            .typescript_resolution
            .mapped_answer("src/helper.ts", "tool"),
        Some(Some("src/part.ts"))
    );
    let mut different = metadata;
    different[1].1 = r#"{"extends":"./tsconfig.json","files":["src/main.ts"],"compilerOptions":{"paths":{"tool":["other"]}}}"#;
    let warm = configuration_view(&refs, &different, 2, Some(&equal));
    assert!(!warm.typescript_resolution.owns("src/helper.ts"));
    assert_eq!(
        warm.typescript_resolution
            .mapped_answer("src/helper.ts", "tool"),
        None
    );
    assert_eq!(
        warm.typescript_resolution
            .mapped_answer("src/main.ts", "tool"),
        Some(Some("other.ts"))
    );
    same_publication(&warm, &configuration_view(&refs, &different, 2, None));
    different[1].1 = r#"{"extends":"./tsconfig.json","files":["src/main.ts","src/helper.ts"],"compilerOptions":{"paths":{"tool":["other"]}}}"#;
    let selected = configuration_view(&refs, &different, 3, Some(&warm));
    assert_eq!(
        selected
            .typescript_resolution
            .mapped_answer("src/helper.ts", "tool"),
        Some(Some("other.ts"))
    );
    same_publication(&selected, &configuration_view(&refs, &different, 3, None));
    different[1].1 = r#"{"extends":"./tsconfig.json","files":["src/main.ts","src/helper.ts"],"compilerOptions":{"paths":{"tool":["missing"]}}}"#;
    let missing = configuration_view(&refs, &different, 4, Some(&selected));
    assert_eq!(
        missing
            .typescript_resolution
            .mapped_answer("src/helper.ts", "tool"),
        Some(None)
    );
    same_publication(&missing, &configuration_view(&refs, &different, 4, None));
}

#[test]
fn a_configuration_comment_edit_resolves_no_files() {
    let files = [
        source_file("main.ts", LEFT),
        source_file("part.ts", DECLARATION),
    ];
    let metadata = [(
        "tsconfig.json",
        r#"{"compilerOptions":{"paths":{"tool":["part"]}}}"#,
    )];
    let refs = files.iter().collect::<Vec<_>>();
    let first = configuration_view(&refs, &metadata, 1, None);
    let edited = [(
        "tsconfig.json",
        "{ // comment\n \"compilerOptions\": {\"paths\": {\"tool\": [\"part\"]}}}",
    )];
    crate::analyzer::module::typescript::PROGRAM_WORK.take();
    let warm = configuration_view(&refs, &edited, 2, Some(&first));
    assert_eq!(
        crate::analyzer::module::typescript::PROGRAM_WORK.take(),
        (0, 0, 0)
    );
    same_publication(&warm, &configuration_view(&refs, &edited, 2, None));
}

#[test]
fn stored_rows_survive_an_unrelated_import_edit_and_check_their_own_options() {
    let main = source_file("main.ts", LEFT);
    let part = source_file("part.ts", DECLARATION);
    let other = source_file(
        "other.ts",
        "import { part } from './part'; export function call() { part(); }",
    );
    let changed = source_file(
        "other.ts",
        "import { part } from './missing'; export function call() { part(); }",
    );
    let metadata = [(
        "tsconfig.json",
        r#"{"compilerOptions":{"paths":{"tool":["part"]}}}"#,
    )];
    let first = configuration_view(&[&main, &part, &other], &metadata, 1, None);
    let rows = [&main, &part].map(|file| {
        (
            file.path(),
            first
                .static_replay_artifact(file.path())
                .expect("stored row"),
        )
    });
    let path = ProjectPath::new("tsconfig.json").expect("configuration path");
    let key = crate::test_capture::static_key(metadata[0].1);
    let files = [&main, &part, &changed];
    let sources = files
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()));
    let language = Language::from_identity_segment("typescript").expect("language");
    for (text, restored_count) in [
        (metadata[0].1, 2),
        (r#"{"compilerOptions":{"paths":{"tool":["missing"]}}}"#, 1),
    ] {
        let meta = [PackageSource::new(&path, text).with_identity(&key)];
        let namespace = ModulePlacementInput::project(
            &SymbolNamespace::Local,
            &language,
            &sources,
            &meta,
            &[],
            ExactPackageLimits::new(16, 32_768),
        )
        .expect("restart namespace");
        let restarted =
            WorkspaceSemantics::prepare_captured_project_facts_after(namespace, &files, 2, None)
                .expect("restart preparation")
                .build_with_replay(None, &|path, context| {
                    rows.iter()
                        .find(|(name, row)| {
                            *name == path && row.context.as_ref() == context.as_ref()
                        })
                        .map(|(_, row)| Arc::clone(&row.bytes))
                })
                .expect("stored restart")
                .semantics;
        assert_eq!(
            restarted
                .static_resolution
                .replay
                .as_ref()
                .expect("replay")
                .restored,
            restored_count
        );
        same_publication(
            &restarted,
            &configuration_view(&files, &[("tsconfig.json", text)], 2, None),
        );
    }
}

#[test]
fn recorded_mapping_answers_substitute_specifier_extensions() {
    let files = [
        source_file(
            "main.ts",
            "import { part } from '@/tool.js'; export function run() { part(); }",
        ),
        source_file("src/tool.ts", DECLARATION),
        source_file("src/tool.js", DECLARATION),
    ];
    let metadata = [(
        "tsconfig.json",
        r#"{"compilerOptions":{"paths":{"@/*":["src/*"]}}}"#,
    )];
    let view = configuration_view(&files.iter().collect::<Vec<_>>(), &metadata, 1, None);
    assert_eq!(
        view.typescript_resolution
            .mapped_answer("main.ts", "@/tool.js"),
        Some(Some("src/tool.ts"))
    );
}

#[test]
fn a_missing_mapping_target_does_not_select_the_project_index() {
    let files = [
        source_file("main.ts", LEFT),
        source_file("index.js", DECLARATION),
    ];
    for (target, answer) in [("missing", None), (".", Some("index.js"))] {
        let config = serde_json::json!({"compilerOptions":{"paths":{"tool":[target]}}}).to_string();
        let metadata = [("tsconfig.json", config.as_str())];
        let view = configuration_view(&[&files[0], &files[1]], &metadata, 1, None);
        assert_eq!(
            view.typescript_resolution.mapped_answer("main.ts", "tool"),
            Some(answer)
        );
    }
}

#[test]
fn recorded_node10_answers_try_later_types_before_javascript() {
    let files = [
        source_file("main.ts", LEFT),
        source_file("first.js", DECLARATION),
        source_file("second.ts", DECLARATION),
    ];
    let metadata = [(
        "tsconfig.json",
        r#"{"compilerOptions":{"moduleResolution":"node10","paths":{"tool":["first","second"]}}}"#,
    )];
    let view = configuration_view(&files.iter().collect::<Vec<_>>(), &metadata, 1, None);
    assert_eq!(
        view.typescript_resolution.mapped_answer("main.ts", "tool"),
        Some(Some("second.ts"))
    );
}

#[test]
fn stored_rows_keep_only_used_mapping_answers() {
    let files = [
        source_file("main.ts", LEFT),
        source_file("part.ts", DECLARATION),
    ];
    let options = |unused: usize| {
        let mut paths = serde_json::Map::new();
        paths.insert("tool".into(), serde_json::json!(["part"]));
        for number in 0..unused {
            paths.insert(
                format!("unused{number}"),
                serde_json::json!([format!("missing{number}")]),
            );
        }
        serde_json::json!({"compilerOptions":{"paths": paths}}).to_string()
    };
    let small_text = options(0);
    let large_text = options(300);
    let small = configuration_view(
        &files.iter().collect::<Vec<_>>(),
        &[("tsconfig.json", &small_text)],
        1,
        None,
    );
    let large = configuration_view(
        &files.iter().collect::<Vec<_>>(),
        &[("tsconfig.json", &large_text)],
        1,
        None,
    );
    for file in &files {
        let before = small
            .static_replay_artifact(file.path())
            .expect("small row");
        let after = large
            .static_replay_artifact(file.path())
            .expect("large row");
        assert_eq!(
            before.bytes.len(),
            after.bytes.len(),
            "unused mappings do not grow a stored row"
        );
    }
}

#[test]
fn disagreeing_references_log_once_for_the_root() {
    let files = (0..8)
        .map(|number| source_file(&format!("src/user{number}.ts"), LEFT))
        .collect::<Vec<_>>();
    let metadata = [
        (
            "tsconfig.json",
            r#"{"files":[],"references":[{"path":"a.json"},{"path":"b.json"}]}"#,
        ),
        (
            "a.json",
            r#"{"files":[],"compilerOptions":{"paths":{"tool":["a"]}}}"#,
        ),
        (
            "b.json",
            r#"{"files":[],"compilerOptions":{"paths":{"tool":["b"]}}}"#,
        ),
    ];
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .install()
        .expect("recorder");
    let first = configuration_view(&files.iter().collect::<Vec<_>>(), &metadata, 1, None);
    let changed = source_file(
        "src/user0.ts",
        "import { part } from 'tool'; export function run() { part(); part(); }",
    );
    let mut current = files.iter().collect::<Vec<_>>();
    current[0] = &changed;
    let _warm = configuration_view(&current, &metadata, 2, Some(&first));
    drop(recorder);
    let records = drain.queued_records();
    assert_eq!(
        records
            .iter()
            .filter(
                |record| record.message() == "referenced configurations disagree on path mappings"
            )
            .count(),
        1
    );
}

#[test]
fn a_lock_file_that_comes_or_goes_reaches_the_workspace_links() {
    let kept = [
        source_file(
            "src/main.ts",
            "import { tool } from '@app/tool'; export function run() { tool(); }",
        ),
        source_file("packages/tool/index.ts", "export function tool() {}"),
    ];
    let files = kept.iter().collect::<Vec<_>>();
    let packages = [
        (
            "package.json",
            r#"{"name":"app","workspaces":["packages/*"],"dependencies":{"@app/tool":"*"}}"#,
        ),
        (
            "packages/tool/package.json",
            r#"{"name":"@app/tool","version":"1.2.0-next.1","exports":"./index.ts"}"#,
        ),
    ];
    let plain = r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#;
    let strict = r#"{"compilerOptions":{"moduleResolution":"bundler","strict":true}}"#;
    let mut previous = None;
    let steps = [
        (None, plain, true),
        // Only npm links a prerelease for `*`, and only its lock file tells that npm is used.
        (Some("{}"), plain, true),
        (Some(r#"{"lockfileVersion":3}"#), plain, false),
        (None, plain, true),
        (Some("{}"), strict, true),
        (None, plain, true),
    ];
    for (revision, (lock, config, is_read)) in (1..).zip(steps) {
        let mut metadata = packages.to_vec();
        metadata.push(("tsconfig.json", config));
        metadata.extend(lock.map(|text| ("package-lock.json", text)));
        crate::static_resolution::MANIFEST_READS.take();
        let warm = configuration_view(&files, &metadata, revision, previous.as_ref());
        assert_eq!(
            crate::static_resolution::MANIFEST_READS.take() > 0,
            is_read,
            "{lock:?}"
        );
        same_publication(
            &warm,
            &configuration_view(&files, &metadata, revision, None),
        );
        let expected = lock.map(|_| "packages/tool/index.ts".to_owned());
        assert_eq!(reached(&warm), Vec::from_iter(expected), "{lock:?}");
        previous = Some(warm);
    }
}

#[test]
fn an_edit_of_the_manifest_and_the_configuration_equals_a_cold_build() {
    let kept = [
        source_file(
            "src/main.ts",
            "import { part } from 'tool'; import { kit } from '@app/kit';
            export function run() { part(); kit(); }",
        ),
        source_file("src/first.ts", DECLARATION),
        source_file("src/second.ts", DECLARATION),
        source_file("packages/kit/index.ts", "export function kit() {}"),
        source_file(
            "src/legacy.js",
            "const { leaf } = require('./leaf'); function read() { leaf(); }",
        ),
        source_file(
            "src/leaf.js",
            "function leaf() {} module.exports = { leaf };",
        ),
    ];
    let files = kept.iter().collect::<Vec<_>>();
    let kit = r#"{"name":"@app/kit","version":"1.0.0","exports":"./index.ts"}"#;
    let state = |package: &str,
                 target: &str,
                 revision: u64,
                 previous: Option<&WorkspaceSemantics>| {
        let config = format!(
            r#"{{"compilerOptions":{{"moduleResolution":"bundler","paths":{{"tool":["src/{target}"]}}}}}}"#
        );
        let metadata = [
            ("package.json", package),
            ("packages/kit/package.json", kit),
            ("tsconfig.json", config.as_str()),
        ];
        configuration_view(&files, &metadata, revision, previous)
    };
    let module = r#"{"name":"app","type":"module","workspaces":["packages/*"],
        "dependencies":{"@app/kit":"workspace:*"}}"#;
    let commonjs = r#"{"name":"app","workspaces":["packages/*"],
        "dependencies":{"@app/kit":"workspace:^2.0.0"}}"#;
    let mut previous = state(module, "first", 1, None);
    for (revision, package, target, expected) in [
        (2, commonjs, "second", ["src/leaf.js", "src/second.ts"]),
        (
            3,
            module,
            "first",
            ["packages/kit/index.ts", "src/first.ts"],
        ),
    ] {
        let warm = state(package, target, revision, Some(&previous));
        same_publication(&warm, &state(package, target, revision, None));
        assert_eq!(reached(&warm), expected, "{package}");
        previous = warm;
    }
}
