use std::{collections::BTreeMap, fs};

use rift_protocol::identity::SymbolAddress;

use super::super::overlay::objects_assembled;
use super::super::{SourceVisibility, TextFileInclusion, WorkspaceIndex, WorkspaceIndexLimits};

#[test]
fn captured_symbol_material_keeps_source_graph_and_binding_facts() {
    let root = tempfile::tempdir().expect("workspace");
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
    )
    .expect("captured metadata");
    fs::write(
        root.path().join("lib.rs"),
        "/// Original.\npub fn kept() {}\n",
    )
    .expect("captured source");
    let index = WorkspaceIndex::build(
        root.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    let matched = index.symbols("kept").expect("physical declaration")[0];
    let object = index.assembled_symbol(matched).expect("canonical facts");
    let identity = object.identity().expect("established identity").clone();
    let view = index.symbol_view().expect("captured material");
    assert!(std::ptr::eq(view.normalized_graph(), index.own_graph()));
    let graph = view.normalized_graph();
    let member = (0..graph.record_count())
        .flat_map(|position| graph.record_contributions(position))
        .find(|row| row.facts().is_some_and(|facts| facts.name() == "kept"))
        .expect("declaration");
    let provider = member.key().reference().symbol().as_str();
    assert!(
        view.declarations
            .own_provider()
            .any(|rows| std::ptr::eq(rows[0].0.as_str(), provider))
    );
    assert_eq!(
        view.object_by_identity(&identity)
            .expect("object")
            .expect("found")
            .facts(),
        object.facts()
    );
    let (bindings, total) = view
        .symbols_by_identity_page(&identity, 0, 1)
        .expect("page");
    assert_eq!(total, 1);
    assert_eq!(bindings[0].symbol.item_range, matched.symbol.item_range);
    let path = matched.file.path().clone();
    drop(index);
    fs::remove_file(root.path().join("lib.rs")).expect("remove live source");
    assert_eq!(
        view.file(&path).expect("retained source").source(),
        "/// Original.\npub fn kept() {}\n"
    );
    assert!(
        view.object_by_identity(&identity)
            .expect("retained object")
            .is_some()
    );
}

#[test]
fn captured_syntax_elements_keep_inline_framework_source_after_current_context_changes() {
    let root = tempfile::tempdir().expect("workspace");
    let text = "import {Component} from '@angular/core'; @Component({template:`<p>{{ title }}</p>`}) export class Beacon {}";
    fs::write(root.path().join("package.json"), "{}").expect("package context");
    fs::write(root.path().join("component.ts"), text).expect("component source");
    let index = WorkspaceIndex::build(
        root.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    let path = rift_core::ProjectPath::new("component.ts").expect("path");
    let position = u64::try_from(text.find("title").expect("template bytes")).expect("position");
    let original = index
        .syntax(&path)
        .map(|document| {
            document.map(|document| {
                document
                    .syntax_elements_at(position)
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>()
            })
        })
        .expect("original syntax elements")
        .expect("selected source");
    assert!(
        original
            .iter()
            .any(|syntax_element| syntax_element.kind == "interpolation")
    );
    let view = index.symbol_view().expect("captured material");
    assert_eq!(view.frameworks[&path].templates.len(), 1);
    drop(index);
    fs::write(root.path().join("component.ts"), "export class Changed {}").expect("new source");
    fs::write(root.path().join("package.json"), "{\"name\":\"changed\"}")
        .expect("new package context");
    assert_eq!(
        view.syntax(&path)
            .map(|document| document.map(|document| document
                .syntax_elements_at(position)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()))
            .expect("captured syntax elements"),
        Some(original)
    );
    assert_eq!(view.file(&path).expect("captured source").source(), text);
    assert_eq!(
        view.syntax(&path)
            .map(|document| document.map(|document| document
                .syntax_elements_at(u64::MAX)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()))
            .expect("outside source"),
        Some(Vec::new())
    );
    assert!(
        view.syntax(&rift_core::ProjectPath::new("missing.ts").expect("missing path"))
            .map(|document| document.map(|document| document
                .syntax_elements_at(0)
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()))
            .expect("missing captured source")
            .is_none()
    );
}

#[test]
fn a_framework_answers_for_the_source_it_checked_alone() {
    let path = rift_core::ProjectPath::new("component.ts").expect("path");
    let text = "import {Component} from '@angular/core'; @Component({template:`<p>{{ title }}</p>`}) class Beacon {}";
    let blob = |byte| {
        rift_core::FileKey::captured(
            std::path::Path::new("fixture"),
            rift_core::FileIdentity::Blob {
                id: rift_core::GitBlobId::from_bytes([byte; 20]),
                length: text.len() as u64,
            },
        )
    };
    let identity = blob(0);
    let sources = [rift_analysis::PackageSource::new(&path, text).with_identity(&identity)];
    let context = rift_analysis::FrameworkContext::resolve(
        &sources,
        &[],
        rift_syntax::SyntaxLimits::default(),
        &|| false,
    )
    .expect("framework context");
    let retained = context
        .for_source(&path, Some(&identity))
        .expect("checked source");
    assert_eq!(retained.templates.len(), 1);
    assert!(context.for_source(&path, Some(&blob(1))).is_none());
}

fn built(root: &std::path::Path) -> WorkspaceIndex {
    WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index")
}

/// How many objects of a directory `read` assembles on this thread.
fn assembled<T>(read: impl FnOnce() -> T) -> (T, usize) {
    let before = objects_assembled();
    let answer = read();
    (answer, objects_assembled() - before)
}

#[test]
fn a_named_component_read_assembles_only_the_requested_module() {
    let root = tempfile::tempdir().expect("workspace");
    for number in 0..16 {
        for (extension, text) in [
            ("vue", "<template><p>Title</p></template>"),
            ("svelte", "<p>Title</p>"),
        ] {
            let path = format!("Panel{number}.{extension}");
            fs::write(root.path().join(path), text).expect("component");
        }
    }
    let index = built(root.path());
    let view = index.symbol_view().expect("view");
    let (selected, count) = assembled(|| {
        view.objects_matching(|_, facts| facts.name() == "Panel7.vue")
            .map(|(identity, object)| {
                assert_eq!(object.expect("module").facts().name(), "Panel7.vue");
                identity.as_str()
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(selected, ["rift://symbol/vue/Panel7.vue"]);
    assert_eq!(count, 1);
    let (all, count) = assembled(|| {
        view.objects()
            .map(|(_, object)| object.expect("component").facts().name())
            .collect::<Vec<_>>()
    });
    assert_eq!(all.len(), 32);
    assert!(all.contains(&"Panel7.svelte"));
    assert_eq!(count, 31, "inventory reuses the named component");
}

#[test]
fn a_view_assembles_the_objects_that_are_read() {
    let root = tempfile::tempdir().expect("workspace");
    let source = (0..40)
        .map(|number| format!("def name_{number}():\n    pass\n"))
        .collect::<Vec<_>>()
        .concat();
    fs::write(root.path().join("many.py"), source).expect("source");
    let index = built(root.path());

    let (view, count) = assembled(|| index.symbol_view().expect("view"));
    assert_eq!(count, 0, "the directory and the view need no object");
    let (identities, count) = assembled(|| view.established_identities().collect::<Vec<_>>());
    assert!(identities.len() >= 40, "{}", identities.len());
    assert_eq!(count, 0);

    let matched = index.symbols("name_7").expect("declaration")[0];
    let expected = index.assembled_symbol(matched).expect("readable");
    let identity = expected.identity().expect("established").clone();
    let named = || {
        view.objects_matching(|_, facts| facts.name() == "name_7")
            .map(|(identity, object)| (identity.clone(), object.expect("readable").clone()))
            .collect::<Vec<_>>()
    };
    let (objects, count) = assembled(named);
    assert_eq!(
        (objects, count),
        (vec![(identity.clone(), expected.clone())], 1)
    );
    let (_, count) = assembled(named);
    assert_eq!(count, 0, "an object is assembled once");
    let (object, count) = assembled(|| view.object_by_identity(&identity).expect("read"));
    assert_eq!((object, count), (Some(expected), 0));
    let (known, count) = assembled(|| view.established_identity(&identity));
    assert_eq!((known, count), (Some(&identity), 0));

    let (objects, count) = assembled(|| {
        view.objects()
            .map(|(identity, object)| (identity, object.expect("readable")))
            .collect::<Vec<_>>()
    });
    assert_eq!(count, identities.len() - 1);
    assert!(objects.iter().map(|(identity, _)| *identity).eq(identities));
    for (identity, object) in objects {
        assert_eq!(object.identity(), Some(identity));
    }
}

#[test]
fn a_full_budget_leaves_objects_for_the_first_read() {
    let root = tempfile::tempdir().expect("workspace");
    fs::write(root.path().join("one.py"), "def kept():\n    pass\n").expect("source");
    let mut index = built(root.path());
    index.content_cache.memory_limit = Some(0);
    index.prepare_reads();
    assert!(index.reads_prepared());
    let view = index.symbol_view().expect("view");
    let (read, count) = assembled(|| view.objects().filter(|(_, object)| object.is_ok()).count());
    assert!(read > 0);
    assert_eq!(count, read, "the first read assembled each object");
    assert_eq!(assembled(|| view.objects().count()), (read, 0));
}

#[test]
fn a_prepared_index_of_every_file_holds_its_objects() {
    let root = tempfile::tempdir().expect("workspace");
    fs::write(root.path().join("one.py"), "def kept():\n    pass\n").expect("source");
    let index = built(root.path());
    index.prepare_reads();
    assert!(
        index.uses_prepared(),
        "first edge read needs the use directory"
    );
    assert!(index.edits_prepared(), "first edit needs the lookup tables");
    let view = index.symbol_view().expect("view");
    let (read, count) = assembled(|| view.objects().filter(|(_, object)| object.is_ok()).count());
    assert!(read > 0);
    assert_eq!(count, 0, "the preparation assembled every object");
}

#[test]
fn the_view_of_a_replaced_index_is_built_no_further() {
    let root = tempfile::tempdir().expect("workspace");
    fs::write(root.path().join("one.py"), "def kept():\n    pass\n").expect("source");
    let index = built(root.path());
    index.prepare_view(&|| true);
    assert!(index.symbol_declarations.get().is_none());

    // The next edit arrives while the declarations are built.
    let asked = std::cell::Cell::new(0);
    index.prepare_view(&|| asked.replace(asked.get() + 1) > 0);
    assert_eq!(asked.get(), 2);
    assert!(index.symbol_declarations.get().is_some());
    assert!(!index.view_prepared());

    index.prepare_view(&|| false);
    assert!(index.view_prepared());
}

/// A query that comes while the view is built behind the publication gets the same view.
#[test]
fn a_query_shares_the_view_built_behind_the_publication() {
    let root = tempfile::tempdir().expect("workspace");
    fs::write(root.path().join("one.py"), "def kept():\n    pass\n").expect("source");
    let index = built(root.path());
    let both = std::sync::Barrier::new(2);
    let asked = std::thread::scope(|scope| {
        let query = scope.spawn(|| {
            both.wait();
            index.symbol_view().expect("view")
        });
        let checks = std::cell::Cell::new(0);
        index.prepare_view(&|| {
            checks.set(checks.get() + 1);
            // The declarations are built and the view is next.
            if checks.get() == 2 {
                both.wait();
            }
            false
        });
        query.join().expect("the query's thread")
    });
    let kept = index.symbol_view().expect("view");
    assert!(std::sync::Arc::ptr_eq(&asked, &kept));
}

#[test]
fn an_object_read_after_an_edit_states_the_views_own_tree() {
    let root = tempfile::tempdir().expect("workspace");
    let file = root.path().join("one.py");
    fs::write(&file, "def kept(first):\n    \"\"\"Before.\"\"\"\n").expect("source");
    let index = built(root.path());
    let matched = index.symbols("kept").expect("declaration")[0];
    let expected = index.assembled_symbol(matched).expect("readable");
    let identity = expected.identity().expect("established").clone();
    let (view, count) = assembled(|| index.symbol_view().expect("view"));
    assert_eq!(count, 0);

    fs::write(&file, "def kept(second):\n    \"\"\"After.\"\"\"\n").expect("edit");
    let edited = built(root.path());
    drop(index);
    let after = edited.symbol_view().expect("view");
    let after = after.object_by_identity(&identity).expect("read");
    let before = view.object_by_identity(&identity).expect("read");
    assert_eq!(before, Some(expected));
    assert_ne!(
        after.expect("the edited object").facts(),
        before.expect("the captured object").facts()
    );
}

/// A framework whose context is unresolved keeps every declaration its files hold, so it
/// leaves the captured object inventory complete; a file left out of the index does not
/// (#759).
#[test]
fn captured_object_inventory_stays_complete_beside_an_unresolved_framework() {
    let root = tempfile::tempdir().expect("workspace");
    fs::create_dir_all(root.path().join("docs")).expect("docs package");
    fs::write(
        root.path().join("core.ts"),
        "export function construct_core(): number {\n  return 1;\n}\n",
    )
    .expect("plain source");
    fs::write(root.path().join("docs/package.json"), "{\"name\":\"docs\"}")
        .expect("framework manifest");
    fs::write(
        root.path().join("docs/layout.ts"),
        "import {Component} from '@angular/core'; @Component({template: selected}) export class DocsLayout {}",
    )
    .expect("framework source");
    let build = || {
        WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("index")
    };
    let index = build();
    assert!(
        index.warnings().iter().any(|warning| matches!(
            warning,
            super::super::WorkspaceIndexWarning::FrameworkContextUnresolved { .. }
        )),
        "{:?}",
        index.warnings()
    );
    let language = index
        .file(&rift_core::ProjectPath::new("docs/layout.ts").expect("path"))
        .expect("framework source stays indexed")
        .syntax()
        .language()
        .clone();
    assert!(index.symbol_view().expect("view").objects_complete());
    assert!(
        index
            .identity_coverage_complete(&language)
            .expect("coverage")
    );
    fs::write(root.path().join("blob.ts"), "export const held = 1;\0\n").expect("binary source");
    let left_out = build();
    assert!(!left_out.symbol_view().expect("view").objects_complete());
    assert!(
        !left_out
            .identity_coverage_complete(&language)
            .expect("coverage")
    );
}

/// Long declarations retain physical facts alongside other languages.
#[test]
fn a_long_declaration_keeps_its_physical_facts_beside_other_languages() {
    let root = tempfile::tempdir().expect("workspace");
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
    )
    .expect("captured metadata");
    fs::write(root.path().join("lib.rs"), "pub fn finish() {}\n").expect("captured source");
    fs::write(root.path().join("index.ts"), "export function open() {}\n").expect("script");
    let build = || {
        WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("index")
    };
    let language = |index: &WorkspaceIndex, path: &str| {
        index
            .file(&rift_core::ProjectPath::new(path).expect("path"))
            .expect("indexed source")
            .syntax()
            .language()
            .clone()
    };
    let complete = build();
    let rust = language(&complete, "lib.rs");
    let typescript = language(&complete, "index.ts");
    assert!(
        complete
            .identity_coverage_complete(&rust)
            .expect("coverage")
    );

    let name = "n".repeat(8_192 + 1);
    fs::write(
        root.path().join("lib.rs"),
        format!("pub fn {name}() {{}}\npub fn finish() {{}}\n"),
    )
    .expect("captured source");
    let left_out = build();
    let file = left_out
        .file(&rift_core::ProjectPath::new("lib.rs").expect("path"))
        .expect("indexed source");
    assert_eq!(file.syntax().symbols().len(), 2);
    assert_eq!(file.syntax().left_out_symbols().len(), 0);
    assert!(
        left_out
            .warnings()
            .iter()
            .all(|warning| !warning.leaves_inventory_partial()),
        "{:?}",
        left_out.warnings()
    );
    assert!(
        left_out
            .identity_coverage_complete(&rust)
            .expect("coverage")
    );
    assert!(
        left_out
            .identity_coverage_complete(&typescript)
            .expect("coverage")
    );
}

/// `pub fn <name>() {}` padded with a line comment to exactly `bytes` bytes.
fn rust_source_of(name: &str, bytes: usize) -> String {
    let mut source = format!("pub fn {name}() {{}}\n//");
    assert!(
        source.len() < bytes,
        "the fixture must fit its byte count: source={} bytes={bytes}",
        source.len()
    );
    source.push_str(&"x".repeat(bytes - source.len() - 1));
    source.push('\n');
    source
}

fn build_with(root: &std::path::Path, limits: WorkspaceIndexLimits) -> WorkspaceIndex {
    WorkspaceIndex::build(
        root,
        limits,
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index")
}

#[test]
fn syntax_reads_share_the_publication_memory_budget() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let root = tempfile::tempdir().expect("workspace");
    let path = rift_core::ProjectPath::new("lib.rs").expect("path");
    fs::write(root.path().join("lib.rs"), rust_source_of("kept", 1 << 20)).expect("source");
    let allowed = Arc::new(AtomicBool::new(true));
    let check = Arc::clone(&allowed);
    let mut cache = crate::WorkspaceContentCache::default();
    cache.syntax_memory = crate::syntax_memory::SyntaxMemory::new(1 << 30, move |_| {
        check
            .load(Ordering::Acquire)
            .then(|| Box::new(()) as Box<dyn Send>)
    });
    let index = WorkspaceIndex::build_with_languages_cancellable_and_cache(
        root.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        &rift_core::LanguageFileSelections::default(),
        &cache,
        &|| false,
    )
    .expect("publication");
    let view = index.symbol_view().expect("view");
    allowed.store(false, Ordering::Release);
    for result in [view.syntax(&path), index.syntax(&path)] {
        assert_eq!(
            result.expect_err("memory unavailable").slug(),
            rift_error::errors::core::server_memory_limit::SLUG
        );
    }
    assert_eq!(
        view.file(&path).expect("retained").syntax().symbols()[0].name,
        "kept"
    );
}

/// The first byte in the next syntax part still belongs to the inventory.
#[test]
fn a_file_past_the_syntax_bound_leaves_the_object_inventory_complete() {
    const BOUND: usize = 96;
    let root = tempfile::tempdir().expect("workspace");
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
    )
    .expect("captured metadata");
    let mut below = "mod above;\nmod at;\n".to_owned();
    below.push_str(&rust_source_of("below_bound", BOUND - 1 - below.len()));
    fs::write(root.path().join("lib.rs"), below).expect("below");
    fs::write(root.path().join("at.rs"), rust_source_of("at_bound", BOUND)).expect("at");
    fs::write(
        root.path().join("above.rs"),
        rust_source_of("above_bound", BOUND + 1),
    )
    .expect("above");
    let limits = WorkspaceIndexLimits::default()
        .with_syntax(rift_syntax::SyntaxLimits::new(BOUND, 250_000, 256).expect("bounds"));
    let index = build_with(root.path(), limits);
    assert!(index.warnings().is_empty());
    let view = index.symbol_view().expect("view");
    assert!(view.objects_complete());
    let language = index
        .file(&rift_core::ProjectPath::new("at.rs").expect("path"))
        .expect("the source at the bound is parsed")
        .syntax()
        .language()
        .clone();
    assert!(view.identity_coverage_complete(&language));
    assert!(
        index
            .identity_coverage_complete(&language)
            .expect("coverage")
    );
    for (name, held) in [
        ("below_bound", true),
        ("at_bound", true),
        ("above_bound", true),
    ] {
        assert_eq!(
            !index.symbols(name).expect("lookup").is_empty(),
            held,
            "{name}"
        );
    }
}

/// D37: a file past the per-file byte bound of `[source]` is left out the same way.
#[test]
fn a_file_past_the_source_byte_bound_leaves_the_object_inventory_complete() {
    const BOUND: usize = 96;
    let root = tempfile::tempdir().expect("workspace");
    fs::write(root.path().join("at.rs"), rust_source_of("at_bound", BOUND)).expect("at");
    fs::write(
        root.path().join("above.rs"),
        rust_source_of("above_bound", BOUND + 1),
    )
    .expect("above");
    let limits = WorkspaceIndexLimits {
        file_bytes_max: Some(BOUND),
        ..WorkspaceIndexLimits::default()
    };
    let index = build_with(root.path(), limits);
    assert!(
        matches!(
            index.warnings(),
            [super::super::WorkspaceIndexWarning::FileTooLarge { path, .. }]
                if path.as_str() == "above.rs"
        ),
        "{:?}",
        index.warnings()
    );
    assert!(index.symbol_view().expect("view").objects_complete());
    assert!(!index.symbols("at_bound").expect("lookup").is_empty());
}

/// The warning records one build writes for the files a bound left out, by message.
fn omission_records(drain: &mut rift_tracing::LogDrain) -> Vec<serde_json::Value> {
    drain
        .queued_records()
        .into_iter()
        .filter(|record| {
            [
                "file left out of the index",
                "file held unparsed in the index",
            ]
            .contains(&record.message())
        })
        .map(|record| {
            assert_eq!(record.level(), "info", "{record:?}");
            let mut fields: serde_json::Value =
                serde_json::from_str(record.fields()).expect("fields");
            fields["message"] = serde_json::Value::from(record.message());
            fields
        })
        .collect()
}

/// The log names each file a bound left out once per build, with its bound and measured
/// value, however many files the bound left out.
#[test]
fn a_build_names_every_file_a_bound_left_out() {
    const BOUND: usize = 96;
    const OVERSIZED: usize = 100;
    let root = tempfile::tempdir().expect("workspace");
    fs::write(root.path().join("kept.rs"), "pub fn kept() {}\n").expect("kept");
    for index in 0..OVERSIZED {
        fs::write(
            root.path().join(format!("wide_{index:03}.rs")),
            rust_source_of(&format!("wide_{index}"), BOUND + 1),
        )
        .expect("oversized");
    }
    let limits = WorkspaceIndexLimits {
        file_bytes_max: Some(BOUND),
        ..WorkspaceIndexLimits::default()
    };
    let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
        .capture("info")
        .install()
        .expect("recorder");
    let index = build_with(root.path(), limits);
    assert_eq!(index.warnings().len(), OVERSIZED);
    let records = omission_records(&mut drain);
    let paths: BTreeMap<&str, usize> = records.iter().fold(BTreeMap::new(), |mut seen, record| {
        *seen
            .entry(record["path"].as_str().expect("path"))
            .or_default() += 1;
        seen
    });
    assert_eq!(paths.len(), OVERSIZED);
    assert!(
        paths.values().all(|count| *count == 1),
        "each file is named once per build: {paths:?}"
    );
    let reason = records[0]["reason"].as_str().expect("reason");
    assert!(
        reason.contains(&BOUND.to_string()) && reason.contains(&(BOUND + 1).to_string()),
        "the record carries the bound and the measured value: {reason}"
    );
}

/// A binary file no syntax provider claims holds no declarations, so leaving it out keeps
/// every language's inventory complete; a binary file a provider claims still leaves it
/// partial.
#[test]
fn a_binary_file_of_no_declaration_language_keeps_the_inventory_complete() {
    let root = tempfile::tempdir().expect("workspace");
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
    )
    .expect("captured metadata");
    fs::write(root.path().join("lib.rs"), "pub fn finish() {}\n").expect("captured source");
    fs::write(root.path().join("parser.c.gz"), b"\x1f\x8b\0archive").expect("binary text");
    let build = || {
        WorkspaceIndex::build(
            root.path(),
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("index")
    };
    let index = build();
    assert!(
        index
            .warnings()
            .iter()
            .any(|warning| warning.path().as_str() == "parser.c.gz"),
        "{:?}",
        index.warnings()
    );
    let rust = index
        .file(&rift_core::ProjectPath::new("lib.rs").expect("path"))
        .expect("indexed source")
        .syntax()
        .language()
        .clone();
    assert!(index.symbol_view().expect("view").objects_complete());
    assert!(
        index
            .symbol_view()
            .expect("view")
            .identity_coverage_complete(&rust)
    );
    assert!(index.identity_coverage_complete(&rust).expect("coverage"));

    fs::write(root.path().join("blob.rs"), "pub fn held() {}\0\n").expect("binary source");
    let partial = build();
    assert!(!partial.symbol_view().expect("view").objects_complete());
    assert!(!partial.identity_coverage_complete(&rust).expect("coverage"));
}

/// A module counts as declared for the names in it alone, not for a folder or a file whose name
/// only begins the same way.
#[test]
fn a_module_is_declared_by_its_own_names_alone() {
    let root = tempfile::tempdir().expect("workspace");
    fs::create_dir(root.path().join("lib")).expect("fixture folder");
    for path in ["lib.ts", "lib-two.ts", "lib/a.ts", "more.ts"] {
        fs::write(root.path().join(path), "export function held() {}\n").expect("fixture file");
    }
    let index = build_with(root.path(), WorkspaceIndexLimits::default());
    let view = index.symbol_view().expect("view");
    for (module, declared) in [
        ("lib", true),
        ("lib-two", true),
        ("lib/a", true),
        ("more", true),
        ("li", false),
        ("lib-tw", false),
        ("lib/a/b", false),
        ("lib/b", false),
        ("none", false),
    ] {
        let address = format!("rift://symbol/typescript/{module}#missing");
        let address = SymbolAddress::parse(&address).expect("fixture address");
        let answer = view.declares_module(&address).expect("module address");
        assert_eq!(answer, declared, "{module}");
    }
}

#[test]
fn a_named_read_checks_only_the_matching_records() {
    use std::fmt::Write as _;
    let root = tempfile::tempdir().expect("workspace");
    let mut source = String::new();
    for i in 0..200 {
        writeln!(source, "def entry_{i}():\n    pass").expect("write fixture");
    }
    fs::write(root.path().join("many.py"), source).expect("source");
    let index = built(root.path());
    let view = index.symbol_view().expect("view");
    let calls = std::cell::Cell::new(0);
    let entries = view
        .objects_matching_names(&["entry_42"], None, |_, facts| {
            calls.set(calls.get() + 1);
            facts.name() == "entry_42"
        })
        .map(|(_, object)| object.expect("object").facts().name())
        .collect::<Vec<_>>();
    assert_eq!(entries, ["entry_42"]);
    assert_eq!(calls.get(), 1);
}

#[test]
fn a_named_lookup_finds_modules_without_declarations() {
    let root = tempfile::tempdir().expect("workspace");
    for path in ["empty.ts", "empty.js", "types.d.ts", "other.mjs"] {
        fs::write(root.path().join(path), "// file module\n").expect("module");
    }
    let index = built(root.path());
    let modules = index
        .undeclared_file_modules(|| Ok(()))
        .collect::<Result<std::collections::BTreeSet<_>, _>>()
        .expect("module inventory");
    assert!(
        modules
            .iter()
            .any(|address| address.path().specifier() == "empty")
    );
    let mut found = std::collections::BTreeSet::new();
    for module in &modules {
        found.extend(index.undeclared_file_modules_named(&module.path().specifier()));
    }
    assert_eq!(found, modules);
}
