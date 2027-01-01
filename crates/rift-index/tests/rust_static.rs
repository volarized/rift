//! Stored Rust edges from captured source without a language engine.

use super::occurrence_support;
use super::occurrence_support::{owned_occurrences, owner as occurrence_owner};

use rift_core::{SourceVisibility, TextFileInclusion};
use rift_index::{WorkspaceIndex, WorkspaceIndexLimits};
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::EdgeKind;

#[test]
fn test_rust_static_edges_keep_declared_types_and_members() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "mod jobs; use crate::jobs::{Task, leaf as run}; trait Run { fn execute(&self); } fn root(task: &Task) { run(); Task::new(); task.execute(); }").expect("root source");
    std::fs::write(root.join("src/jobs.rs"), "use crate::Run; pub struct Value; impl Value { fn open(&self) {} } pub struct Task { value: Value } pub fn leaf() {} impl Task { pub fn new() -> Self { Self { value: Value } } fn read(&mut self, value: Value) { self.value = value; let value = &self.value; self.value.open(); } } impl Run for Task { fn execute(&self) {} }").expect("module source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    let owners = index
        .own_graph()
        .records()
        .iter()
        .filter_map(|record| record.identity())
        .collect::<std::collections::BTreeSet<_>>();
    let uses = owned_occurrences(&index);
    let kinds = uses
        .iter()
        .filter(|row| owners.contains(occurrence_owner(row)))
        .flat_map(|row| row.kinds.iter().copied())
        .collect::<std::collections::BTreeSet<_>>();
    for kind in [
        EdgeKind::Calls,
        EdgeKind::Contains,
        EdgeKind::Implements,
        EdgeKind::Overrides,
        EdgeKind::Imports,
        EdgeKind::HasType,
        EdgeKind::Reads,
        EdgeKind::Writes,
    ] {
        assert!(kinds.contains(&kind), "missing {kind:?}: {kinds:?}");
    }
    assert!(uses.iter().any(|row| {
        row.kinds.contains(&EdgeKind::Calls)
            && row
                .owner
                .as_ref()
                .is_some_and(|owner| owner.candidate.owner.as_str().ends_with("#Task/read"))
            && row.target.candidate.owner.as_str().ends_with("#Value/open")
    }));
}

#[test]
fn test_rust_impl_only_module_keeps_imported_calls_and_type_members() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(
        root.join("src/lib.rs"),
        "mod jobs; pub struct Task; pub fn leaf() {}",
    )
    .expect("root source");
    std::fs::write(
        root.join("src/jobs.rs"),
        "use crate::{Task, leaf}; impl Task { fn run(&self) { leaf(); } }",
    )
    .expect("module source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert!(owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Calls
            && edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("/fixture#leaf")
    }));
    assert!(owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Contains
            && occurrence_owner(&edge).as_str().ends_with("/fixture#Task")
            && edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("/fixture#Task/run")
    }));
    assert!(
        owned_occurrences(&index)
            .into_iter()
            .all(
                |edge| !occurrence_owner(&edge).as_str().contains("/jobs#Task")
                    && !edge.target.candidate.owner.as_str().contains("/jobs#Task")
            ),
        "the implementation belongs to the imported type"
    );
}

/// The stored index of a crate whose `facade` module reexports a type and implements it.
fn reexporting_module(facade: &str) -> Result<WorkspaceIndex, rift_error::RiftError> {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    for (path, text) in [
        (
            "Cargo.toml",
            "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        ),
        ("src/lib.rs", "pub mod task; pub mod facade; pub mod outer;"),
        ("src/task.rs", "pub struct Task { pub id: u8 }"),
        (
            "src/outer.rs",
            "pub use crate::facade::Task; pub fn take(task: crate::facade::Task) -> u8 { task.start() }",
        ),
        ("src/facade.rs", facade),
    ] {
        std::fs::write(root.join(path), text).expect("source");
    }
    WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
}

const REEXPORTING_MODULES: [&str; 6] = [
    "pub use crate::task::Task;\nimpl Task { pub fn start(&self) -> u8 { self.id } }\n",
    "impl Task { pub fn start(&self) -> u8 { self.id } }\npub use crate::task::Task;\n",
    "pub use crate::task::{Task};\nimpl Task { pub fn start(&self) -> u8 { self.id } }\nimpl Clone for Task { fn clone(&self) -> Self { Task { id: 0 } } }\n",
    "pub(crate) use crate::task::Task;\nimpl Task { pub fn start(&self) -> u8 { self.id } }\n",
    "pub mod inner { pub struct Task; }\npub use crate::task::Task;\nimpl Task { pub fn start(&self) -> u8 { self.id } }\n",
    "pub use crate::task::Task;\npub trait Run<T> { fn start(&self) -> u8; }\nimpl<T> Run<T> for Task { fn start(&self) -> u8 { self.id } }\n",
];

#[test]
fn test_rust_reexporting_module_that_implements_the_type_is_indexed() {
    for facade in REEXPORTING_MODULES {
        let index = reexporting_module(facade).unwrap_or_else(|error| {
            panic!("{facade}: {error:?}");
        });
        let view = index.symbol_view().expect("symbols");
        let mut keys = std::collections::BTreeSet::new();
        for record in view.normalized_graph().records() {
            for key in record.contributions() {
                assert!(
                    keys.insert(key.reference().symbol().as_str().to_owned()),
                    "{facade}: one provider symbol belongs to one record: {key:?}"
                );
            }
        }
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == EdgeKind::HasType
                    && occurrence_owner(&edge)
                        .as_str()
                        .ends_with("/fixture/outer#take")
                    && edge
                        .target
                        .candidate
                        .owner
                        .as_str()
                        .ends_with("/fixture/task#Task")),
            "{facade}"
        );
    }
}

#[test]
fn test_rust_reexport_and_implementation_of_one_type_are_two_symbols() {
    for facade in REEXPORTING_MODULES {
        let index = reexporting_module(facade).unwrap_or_else(|error| {
            panic!("{facade}: {error:?}");
        });
        let view = index.symbol_view().expect("symbols");
        let sources = |identity: &str| {
            view.normalized_graph()
                .records()
                .iter()
                .filter(|record| {
                    record
                        .identity()
                        .is_some_and(|id| id.as_str().ends_with(identity))
                })
                .flat_map(rift_core::SymbolRecord::contributions)
                .map(|key| {
                    let symbol = key.reference().symbol().as_str();
                    symbol
                        .strip_prefix("rift://declaration/rust/src/")
                        .unwrap_or(symbol)
                        .to_owned()
                })
                .collect::<std::collections::BTreeSet<_>>()
        };
        let implementations = facade.matches("impl").count();
        let ordinal = |position: usize| match position {
            0 => "facade.rs/Task".to_owned(),
            later => format!("facade.rs/Task#{later}"),
        };
        assert_eq!(
            sources("/fixture/task#Task"),
            (0..implementations)
                .map(ordinal)
                .chain(["task.rs/Task".to_owned()])
                .collect(),
            "{facade}: every implementation is a contribution of the type"
        );
        assert_eq!(
            sources("/fixture/facade#Task"),
            [ordinal(implementations)].into(),
            "{facade}: the reexport is a symbol of its own"
        );
        let edge = |kind: EdgeKind, from: &str, to: &str| {
            owned_occurrences(&index).into_iter().any(|edge| {
                edge.kinds[0] == kind
                    && occurrence_owner(&edge).as_str().ends_with(from)
                    && edge.target.candidate.owner.as_str().ends_with(to)
            })
        };
        for (kind, from, to) in [
            (EdgeKind::Aliases, "/facade#Task", "/task#Task"),
            (EdgeKind::Contains, "/task#Task", "/task#Task/start"),
            (EdgeKind::Reads, "/task#Task/start", "/task#Task/id"),
        ] {
            assert!(edge(kind, from, to), "{facade}: {kind:?} {from} -> {to}");
        }
        // The outer module imports Task alone. Its inherent method is in scope,
        // but the method of the Run trait would require a trait import.
        assert_eq!(
            edge(EdgeKind::Calls, "/outer#take", "/task#Task/start"),
            !facade.contains("trait Run"),
            "{facade}"
        );
        assert!(
            !edge(EdgeKind::HasType, "/facade#Task", "/task#Task")
                && !edge(EdgeKind::Contains, "/fixture/facade", "/facade#Task"),
            "{facade}: the reexport declares nothing"
        );
    }
}

fn candidate_source_spans(
    index: &WorkspaceIndex,
    id: &SymbolAddress,
) -> Vec<rift_protocol::read::SourceUnitSpan> {
    let request = serde_json::from_value(serde_json::json!({
        "fqdn": id,
    }))
    .expect("candidate request");
    let rift_protocol::symbol_read::SymbolCandidatesResult { candidates, .. } = index
        .symbol_candidates(&request)
        .expect("catalog")
        .read(&request)
        .expect("candidate page");
    candidates
        .into_iter()
        .flat_map(|candidate| candidate.sources)
        .map(|source| {
            let rift_protocol::identity::SourceTarget::Path(path) = source.uri.target() else {
                panic!("physical source")
            };
            rift_protocol::read::SourceUnitSpan {
                unit: rift_protocol::identity::SourceAddress::builder(
                    rift_protocol::identity::SourceNamespace::Local,
                    rift_protocol::identity::SourceTarget::Path(path.clone()),
                )
                .build()
                .expect("project source"),
                range: source.uri.range().expect("source range").clone(),
            }
        })
        .collect()
}

/// The semantic index ranks a symbol's definition before its implementations (#1025).
/// Candidate source ranges name the same physical declarations.
#[test]
fn test_rust_definition_is_the_first_declaration_in_every_file_order() {
    for module in ["facade", "zfacade"] {
        let root = format!("pub mod task;\npub mod {module};\n");
        let (_directory, index) = fixture_index(
            PLAIN_MANIFEST,
            &[
                ("src/lib.rs", &root),
                (
                    "src/task.rs",
                    "impl Drop for Task { fn drop(&mut self) {} }\npub struct Task { pub size: u8 }\n",
                ),
                (
                    &format!("src/{module}.rs"),
                    "pub use crate::task::Task;\nimpl Task { pub fn size(&self) -> u8 { 1 } }\npub mod inner { use crate::task::Task; impl Clone for Task { fn clone(&self) -> Self { Task { size: 0 } } } }\n",
                ),
            ],
        );
        let view = index.symbol_view().expect("symbols");
        // Only the type has several declarations. The field and method have distinct owners in source.
        let facade = format!("src/{module}.rs");
        for (name, kind, total, path) in [
            ("task#Task", "struct", 4, "src/task.rs"),
            (
                "task#Task/size@field",
                "field_declaration",
                1,
                "src/task.rs",
            ),
            ("task#Task/size@value", "function", 1, facade.as_str()),
        ] {
            let id = rift_protocol::identity::SymbolAddress::parse(&format!(
                "rift://symbol/rust/fixture/{name}"
            ))
            .expect("identity");
            let object = view
                .object_by_identity(&id)
                .expect("object")
                .expect("a declared symbol");
            assert_eq!(object.facts().kind().0, kind, "{module}: {name}");
            assert_eq!(
                object.facts().visibility_spelling(),
                Some("pub"),
                "{module}: {name}"
            );
            let (held, count) = view
                .symbols_by_identity_page(&id, 0, 10)
                .expect("declarations");
            assert_eq!(
                (count, held[0].symbol.kind),
                (total, kind),
                "{module}: {name}"
            );
            assert_eq!(held[0].file.path().as_str(), path);
            let mut spans = candidate_source_spans(&index, &id);
            spans.sort();
            assert_eq!(spans.len(), count);
            assert!(spans.windows(2).all(|pair| pair[0] < pair[1]), "{spans:?}");
            let (mut contributions, _) = index
                .symbols_by_identity_page(&id, 0, 10)
                .expect("contributions");
            contributions.sort_by(|left, right| {
                (left.file.path(), left.symbol.item_range.start)
                    .cmp(&(right.file.path(), right.symbol.item_range.start))
            });
            for (contribution, span) in contributions.into_iter().zip(&spans) {
                assert_eq!(
                    span.unit,
                    rift_protocol::read::SourceAddress::local_file(
                        contribution.file.path().as_str()
                    )
                    .expect("fixture file")
                );
                assert_eq!(
                    (span.range.start, span.range.end),
                    (
                        contribution.symbol.item_range.start,
                        contribution.symbol.item_range.end
                    )
                );
            }
            for declaration in &held {
                let position = declaration
                    .file
                    .syntax()
                    .symbols()
                    .iter()
                    .position(|symbol| std::ptr::eq(symbol, declaration.symbol))
                    .expect("held symbol");
                assert_eq!(
                    index
                        .symbol_fqdn_at(declaration.file.path(), position)
                        .expect("address"),
                    Some(id.clone()),
                    "{module}: {name}"
                );
            }
        }
    }
}

#[test]
fn test_rust_binding_does_not_shadow_its_own_initializer() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "fn leaf() -> (u8, u8) { (0, 0) } fn run() { let (leaf, other) = leaf(); } fn plain() { let leaf = leaf(); }").expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert_eq!(
        owned_occurrences(&index)
            .into_iter()
            .filter(|edge| edge.kinds[0] == EdgeKind::Calls
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("/fixture#leaf"))
            .count(),
        2
    );
}

#[test]
fn test_rust_assignment_keeps_the_declared_receiver_type() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "struct Task; impl Task { fn open(&self) {} } fn root(mut value: Task) { value = Task; value.open(); }").expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert_eq!(
        owned_occurrences(&index)
            .into_iter()
            .filter(|edge| edge.kinds[0] == EdgeKind::Calls
                && edge.target.candidate.owner.as_str().ends_with("#Task/open"))
            .count(),
        1
    );
}

#[test]
fn test_rust_local_type_keeps_its_members_and_nested_callables() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(
        root.join("src/lib.rs"),
        "fn root() { struct Task; trait Run { fn open(&self); } impl Task { fn open(&self) { let next = || 1; next(); } } impl Run for Task { fn open(&self) {} } }",
    )
    .expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    // The inherent method owns next. The trait method is a separate member of Task.
    for (from, to) in [
        ("#root/Task", "#root/Task/open@value"),
        ("#root/Task", "#root/Task/open@trait(root::Run)"),
        ("#root/Task/open@value", "#root/Task/open/next"),
    ] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == EdgeKind::Contains
                    && occurrence_owner(&edge).as_str().ends_with(from)
                    && edge.target.candidate.owner.as_str().ends_with(to)),
            "missing {from} -> {to}"
        );
    }
    assert!(
        owned_occurrences(&index)
            .into_iter()
            .any(|edge| edge.kinds[0] == EdgeKind::Calls
                && edge.target.candidate.owner.as_str().ends_with("/open/next"))
    );
}

#[test]
fn test_rust_associated_type_use_keeps_its_declared_member() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(
        root.join("src/lib.rs"),
        "mod jobs; struct Task; trait Run { type Output; fn run(&self) -> Self::Output; }",
    )
    .expect("source");
    std::fs::write(root.join("src/jobs.rs"), "use crate::{Task, Run}; impl Run for Task { type Output = u8; fn run(&self) -> Self::Output { 0 } }").expect("module source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    for target in ["#Task/Output", "#Run/Output"] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == EdgeKind::HasType
                    && edge.target.candidate.owner.as_str().ends_with(target)),
            "missing {target}"
        );
    }
}

#[test]
fn test_rust_trait_defaults_and_bounded_receivers_keep_stored_targets() {
    let source = "pub trait Count { fn remaining(&self) -> usize; fn get(&self) -> usize { self.remaining() } } pub struct Item; impl Count for Item { fn remaining(&self) -> usize { 1 } } pub fn generic<T: Count>(item: &T) -> usize { item.remaining() } pub fn bounded<T>(item: &T) -> usize where T: Count { item.remaining() } pub fn shadow<T: Count>(item: &T) { let item = 1; item.remaining(); } trait Other { fn remaining(&self); } fn ambiguous<T: Count + Other>(item: &T) { item.remaining(); }";
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), source).expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    let view = index.symbol_view().expect("symbols");
    let records = view.normalized_graph().records();
    assert!(
        records.iter().all(|record| record.identity().is_some()),
        "every captured declaration has an identity"
    );
    for from in ["#Count/get", "/fixture#generic", "/fixture#bounded"] {
        for kind in [EdgeKind::Calls, EdgeKind::Reads] {
            assert!(
                owned_occurrences(&index)
                    .into_iter()
                    .any(|edge| edge.kinds[0] == kind
                        && occurrence_owner(&edge).as_str().ends_with(from)
                        && edge
                            .target
                            .candidate
                            .owner
                            .as_str()
                            .ends_with("#Count/remaining")),
                "missing {kind:?} {from} -> Count.remaining"
            );
        }
    }
    assert!(owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Implements
            && occurrence_owner(&edge).as_str().ends_with("/fixture#Item")
            && edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("/fixture#Count")
    }));
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Calls
            && ["/fixture#shadow", "/fixture#ambiguous"]
                .iter()
                .any(|from| occurrence_owner(&edge).as_str().ends_with(from))
    }));
}

#[test]
fn test_rust_default_features_keep_active_facts_and_refuse_unknown_conditions() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(root.join("Cargo.toml"), "[package]\nname='fixture'\nversion='0.1.0'\n[features]\ndefault=['standard']\nstandard=['std']\nstd=[]\noff=[]\n").expect("manifest");
    let source = "#[cfg(feature=\"std\")]\npub fn leaf() -> u8 { 1 }\n#[cfg(not(feature=\"std\"))]\npub fn leaf() -> u8 { 2 }\npub fn useit() -> u8 { leaf() }\npub use crate::leaf as selected; fn alias_call() { selected(); }\n#[cfg(feature=\"off\")] fn inactive() { leaf(); }\n#[cfg(unknown)] fn mystery() {}\nfn unknown_call() { mystery(); }\n#[cfg(feature=\"std\")] pub mod active;\nuse crate::active::child; fn module_call() { child(); } #[cfg(feature=\"off\")] mod inactive_module; #[cfg(unknown)] mod uncertain_module;";
    std::fs::write(root.join("src/lib.rs"), source).expect("source");
    std::fs::write(root.join("src/active.rs"), "pub fn child() {}").expect("module source");
    for file in ["inactive_module.rs", "uncertain_module.rs"] {
        std::fs::write(
            root.join("src").join(file),
            "fn leaf() {} fn root() { leaf(); }",
        )
        .expect("conditional module source");
    }
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    let view = index.symbol_view().expect("symbols");
    assert!(
        view.normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some())
    );
    for (from, to, kind) in [
        ("/fixture#useit", "/fixture#leaf", EdgeKind::Calls),
        ("/fixture#module_call", "/active#child", EdgeKind::Calls),
    ] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == kind
                    && occurrence_owner(&edge).as_str().ends_with(from)
                    && edge.target.candidate.owner.as_str().ends_with(to)),
            "missing {from} -> {to}"
        );
    }
    assert!(owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Imports
            && edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("/active#child")
    }));
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Calls
            && ["/fixture#inactive", "/fixture#unknown_call"]
                .iter()
                .any(|from| occurrence_owner(&edge).as_str().ends_with(from))
    }));
    // Inside either module the call and its target have the same gate.
    // The gate does not expose a function to an unguarded caller.
    for module in ["inactive_module", "uncertain_module"] {
        let owner = format!("rift://symbol/rust/fixture/{module}");
        let leaf = format!("{owner}#leaf");
        let root = format!("{owner}#root");
        let edges = owned_occurrences(&index);
        let mut internal = edges
            .iter()
            .filter(|edge| occurrence_owner(edge).as_str().starts_with(&owner))
            .map(|edge| {
                (
                    edge.kinds[0],
                    occurrence_owner(edge).as_str(),
                    edge.target.candidate.owner.as_str(),
                )
            })
            .collect::<Vec<_>>();
        let mut expected = [
            (EdgeKind::Contains, owner.as_str(), leaf.as_str()),
            (EdgeKind::Contains, owner.as_str(), root.as_str()),
            (EdgeKind::Calls, root.as_str(), leaf.as_str()),
        ];
        expected.sort_unstable();
        internal.sort_unstable();
        assert_eq!(internal, expected);
    }
    assert!(owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Aliases
            && edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("/fixture#leaf")
    }));
}

#[test]
fn test_rust_unknown_method_alternatives_do_not_select_an_active_decoy() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "struct Item; impl Item { fn method() {} } #[cfg(unknown)] impl Item { fn method() {} } fn root() { Item::method(); }").expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert!(
        !owned_occurrences(&index)
            .into_iter()
            .any(|edge| edge.kinds[0] == EdgeKind::Calls)
    );
}

#[test]
fn test_rust_reexport_chains_keep_terminal_trait_facts() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir_all(root.join("src/inner")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "pub mod inner; pub use crate::inner::Count; pub struct Item; impl Count for Item { fn read(&self) -> usize { 1 } } pub fn generic<T: Count>(item: &T) -> usize { item.read() }").expect("root source");
    std::fs::write(
        root.join("src/inner/mod.rs"),
        "mod traits; pub use self::traits::Count;",
    )
    .expect("module source");
    std::fs::write(
        root.join("src/inner/traits.rs"),
        "pub trait Count { fn read(&self) -> usize; }",
    )
    .expect("trait source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    let view = index.symbol_view().expect("symbols");
    assert!(
        view.normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some())
    );
    for kind in [EdgeKind::Implements, EdgeKind::Imports, EdgeKind::Aliases] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == kind
                    && edge
                        .target
                        .candidate
                        .owner
                        .as_str()
                        .ends_with("/fixture/inner/traits#Count")),
            "missing {kind:?} to the authored trait: {:?}",
            owned_occurrences(&index)
                .into_iter()
                .map(|edge| (
                    edge.kinds[0],
                    occurrence_owner(&edge).as_str().to_owned(),
                    edge.target.candidate.owner.as_str().to_owned()
                ))
                .collect::<Vec<_>>()
        );
    }
    for kind in [EdgeKind::Calls, EdgeKind::Reads, EdgeKind::Overrides] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == kind
                    && edge
                        .target
                        .candidate
                        .owner
                        .as_str()
                        .ends_with("/fixture/inner/traits#Count/read")),
            "missing {kind:?} to the authored member"
        );
    }
    assert!(
        owned_occurrences(&index)
            .into_iter()
            .filter(|edge| edge.kinds[0] == EdgeKind::Aliases
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("/fixture/inner/traits#Count"))
            .count()
            >= 2
    );
}

#[test]
fn test_rust_reexport_cycles_and_ambiguous_entries_stay_unresolved() {
    for modules in [
        [
            ("entry.rs", "pub use crate::other::Count;"),
            ("other.rs", "pub use crate::entry::Count;"),
        ],
        [
            (
                "entry.rs",
                "pub use crate::one::Count; pub use crate::other::Count;",
            ),
            ("other.rs", "pub trait Count {}"),
        ],
    ] {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        std::fs::create_dir(root.join("src")).expect("source directory");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='0.1.0'\n",
        )
        .expect("manifest");
        std::fs::write(root.join("src/lib.rs"), "pub mod entry; pub mod other; pub mod one { pub trait Count {} } pub use crate::entry::Count; pub struct Item; impl Count for Item {}").expect("root source");
        for (path, source) in modules {
            std::fs::write(root.join("src").join(path), source).expect("module source");
        }
        let index = WorkspaceIndex::build(
            root,
            WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
        )
        .expect("index");
        assert!(
            !owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == EdgeKind::Implements)
        );
        assert!(!owned_occurrences(&index).into_iter().any(|edge| {
            edge.kinds[0] == EdgeKind::Aliases
                && occurrence_owner(&edge).as_str().ends_with("/fixture#Count")
        }));
    }
}

#[test]
fn test_rust_local_declared_returns_keep_stored_receivers_and_shadowing() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "pub struct Item { pub value: usize } impl Item { pub fn copy(&self) -> Self { Self { value: self.value } } pub fn read(&self) -> usize { self.value } pub fn use_copy(&self) -> usize { let copy = self.copy(); copy.read() } pub fn alias(&self) -> usize { let copy = self.copy(); let next = copy; next.read() } pub fn shadow(&self) { let copy = self.copy(); let copy = 0; copy.read(); } pub fn unknown(&self) { let copy = opaque(); copy.read(); } } fn opaque() -> impl Sized { 0 } pub fn make() -> Item { Item { value: 0 } } pub fn free() { let item = make(); item.read(); }").expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    let view = index.symbol_view().expect("symbols");
    assert!(
        view.normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some())
    );
    for from in ["#Item/use_copy", "#Item/alias", "/fixture#free"] {
        for kind in [EdgeKind::Calls, EdgeKind::Reads] {
            assert!(
                owned_occurrences(&index)
                    .into_iter()
                    .any(|edge| edge.kinds[0] == kind
                        && occurrence_owner(&edge).as_str().ends_with(from)
                        && edge.target.candidate.owner.as_str().ends_with("#Item/read")),
                "missing {kind:?} {from} -> Item.read"
            );
        }
    }
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Calls
            && ["#Item/shadow", "#Item/unknown"]
                .iter()
                .any(|from| occurrence_owner(&edge).as_str().ends_with(from))
            && edge.target.candidate.owner.as_str().ends_with("#Item/read")
    }));
}

#[test]
fn test_rust_reference_and_slice_impls_keep_distinct_stored_identities() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    let source = "pub trait Count { fn read(&self) -> usize; } pub struct Item; impl<'a> Count for &'a Item { fn read(&self) -> usize { 1 } } impl Count for &mut Item { fn read(&self) -> usize { 2 } } impl Count for [u8] { fn read(&self) -> usize { 3 } } impl Count for &[u8] { fn read(&self) -> usize { 4 } }";
    std::fs::write(root.join("src/lib.rs"), source).expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    let view = index.symbol_view().expect("symbols");
    for record in view.normalized_graph().records() {
        assert!(record.identity().is_some(), "missing identity: {record:?}");
    }
    let edges = owned_occurrences(&index).into_iter().collect::<Vec<_>>();
    assert_eq!(
        edges
            .iter()
            .filter(|edge| edge.kinds[0] == EdgeKind::Implements
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("/fixture#Count"))
            .count(),
        4,
        "{edges:?}"
    );
    assert_eq!(
        edges
            .iter()
            .filter(|edge| edge.kinds[0] == EdgeKind::Overrides
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("#Count/read"))
            .count(),
        4,
        "{edges:?}"
    );
    assert!(!edges.iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Implements
            && occurrence_owner(edge).as_str().ends_with("/fixture#Item")
    }));
}

#[test]
fn test_rust_restricted_module_visibility_keeps_stored_imports() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "mod provider; mod consumer;").expect("root source");
    std::fs::write(root.join("src/provider.rs"), "pub(crate) mod nested { pub(crate) trait Count { fn read(&self); } } mod private { pub trait Hidden { fn read(&self); } }").expect("provider source");
    std::fs::write(root.join("src/consumer.rs"), "use crate::provider::nested::Count; use crate::provider::private::Hidden; fn root<T: Count>(item: &T) { item.read(); } fn denied<T: Hidden>(item: &T) { item.read(); }").expect("consumer source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert!(
        index
            .symbol_view()
            .expect("symbols")
            .normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some())
    );
    for kind in [EdgeKind::Imports, EdgeKind::Calls, EdgeKind::Reads] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == kind
                    && edge
                        .target
                        .candidate
                        .owner
                        .as_str()
                        .contains("/provider/nested#Count")),
            "missing {kind:?}: {:?}",
            owned_occurrences(&index).into_iter().collect::<Vec<_>>()
        );
    }
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        matches!(
            edge.kinds[0],
            EdgeKind::Imports | EdgeKind::Calls | EdgeKind::Reads
        ) && edge
            .target
            .candidate
            .owner
            .as_str()
            .contains("/provider/private#Hidden")
    }));
}

#[test]
fn test_rust_field_reads_keep_stored_calls_and_refuse_method_values() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "struct Item { value: usize } impl Item { fn value(&self) -> usize { self.value } fn call(&self) { self.value(); } fn invalid(&self) { self.missing; } fn missing(&self) {} }").expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert!(
        index
            .symbol_view()
            .expect("symbols")
            .normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some())
    );
    // self.value reads the field. In self.value() both the read of the callee and
    // the call select the method, even though its name also denotes a field.
    for (from, to) in [
        ("#Item/value@value", "#Item/value@field"),
        ("#Item/call", "#Item/value@value"),
    ] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == EdgeKind::Reads
                    && occurrence_owner(&edge).as_str().ends_with(from)
                    && edge.target.candidate.owner.as_str().ends_with(to)),
            "missing read from {from} to {to}"
        );
    }
    assert!(owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Calls
            && occurrence_owner(&edge).as_str().ends_with("#Item/call")
            && edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("#Item/value@value")
    }));
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Reads
            && (occurrence_owner(&edge).as_str().ends_with("#Item/invalid")
                || (occurrence_owner(&edge).as_str().ends_with("#Item/call")
                    && edge
                        .target
                        .candidate
                        .owner
                        .as_str()
                        .ends_with("#Item/value@field")))
    }));
}

#[test]
fn test_rust_macro_token_errors_keep_unaffected_stored_facts() {
    // #822: opaque macro matchers must not suppress unrelated source facts.
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    let source = "#[macro_export] macro_rules! marker { (~) => {}; } pub struct Item { pub value: usize } impl Item { pub fn new() -> Self { Self { value: 1 } } pub fn read(&self) -> usize { self.value } } pub fn use_item() -> usize { let item = Item::new(); item.read() }";
    std::fs::write(root.join("src/lib.rs"), source).expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    let view = index.symbol_view().expect("symbols");
    for record in view.normalized_graph().records() {
        assert!(record.identity().is_some(), "missing identity: {record:?}");
    }
    for (kind, from, to) in [
        (EdgeKind::Calls, "/fixture#use_item", "#Item/new"),
        (EdgeKind::Calls, "/fixture#use_item", "#Item/read"),
        (EdgeKind::Reads, "#Item/read", "#Item/value"),
    ] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == kind
                    && occurrence_owner(&edge).as_str().ends_with(from)
                    && edge.target.candidate.owner.as_str().ends_with(to)),
            "missing {kind:?} {from} -> {to}"
        );
    }
}

#[test]
fn test_rust_private_associated_calls_use_the_declaring_module() {
    // #824: an imported type does not change its helper's visibility scope.
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "pub struct Item; mod methods; fn denied() { Item::hidden(1); } mod other { use crate::Item; fn denied() { Item::hidden(1); } }").expect("root source");
    std::fs::write(root.join("src/methods.rs"), "use crate::Item; impl Item { fn hidden<T>(_: T) -> Self { Item } pub fn run() -> Self { Item::hidden(1) } } mod child { use crate::Item; fn nested() { Item::hidden(1); } }").expect("module source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert!(
        index
            .symbol_view()
            .expect("symbols")
            .normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some())
    );
    for from in ["#Item/run", "/child#nested"] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == EdgeKind::Calls
                    && occurrence_owner(&edge).as_str().ends_with(from)
                    && edge
                        .target
                        .candidate
                        .owner
                        .as_str()
                        .ends_with("#Item/hidden")),
            "missing helper call from {from}"
        );
    }
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Calls
            && occurrence_owner(&edge).as_str().ends_with("#denied")
            && edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("#Item/hidden")
    }));
}

#[test]
fn test_rust_reexport_imports_keep_the_written_module() {
    // #828: keep the authored module and terminal declaration as separate facts.
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "pub struct Item; mod bridge; mod client; mod denied { use crate::closed::Item; } mod closed { use crate::Item; }").expect("root source");
    std::fs::write(root.join("src/bridge.rs"), "pub(crate) use crate::Item;")
        .expect("bridge source");
    std::fs::write(
        root.join("src/client.rs"),
        "use crate::bridge::Item; pub fn use_item(_: Item) {}",
    )
    .expect("client source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert!(
        index
            .symbol_view()
            .expect("symbols")
            .normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some())
    );
    for (from, to) in [
        ("/fixture/bridge", "/fixture#Item"),
        ("/fixture/client", "/fixture/bridge"),
    ] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == EdgeKind::Imports
                    && occurrence_owner(&edge).as_str().ends_with(from)
                    && edge.target.candidate.owner.as_str().ends_with(to)),
            "missing {from} -> {to}"
        );
    }
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Imports
            && occurrence_owner(&edge)
                .as_str()
                .ends_with("/fixture/denied")
    }));
    assert!(
        owned_occurrences(&index)
            .into_iter()
            .any(|edge| edge.kinds[0] == EdgeKind::Aliases
                && occurrence_owner(&edge).as_str().ends_with("/bridge#Item")
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("/fixture#Item")),
        "missing reexport alias"
    );
}

#[test]
fn test_rust_function_pointer_results_keep_declared_member_owners() {
    // #832: use declared field returns and subsequent method returns.
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    let source = "pub struct Item { pub value: usize } impl Item { pub fn read(self) -> usize { self.value } pub fn copy(self) -> Item { self } } pub struct Table { pub make: fn() -> Item } pub struct Opaque { pub make: fn() -> Unknown } pub struct Other; impl Other { pub fn read(self) -> usize { 0 } } pub struct OtherTable { pub make: fn() -> Other } mod secrets { use crate::Item; pub struct SecretTable { make: fn() -> Item } } pub fn private(table: &secrets::SecretTable) -> usize { (table.make)().read() } pub fn run(table: &Table) -> usize { (table.make)().read() } pub fn chain(table: &Table) -> usize { (table.make)().copy().read() } pub fn local(table: &Table) -> usize { let item = (table.make)(); item.read() } pub fn unknown(table: &Opaque) { (table.make)().read(); } pub fn method_value(table: &Table) { table.make.read(); } pub fn other(table: &OtherTable) -> usize { (table.make)().read() } pub fn shadow(table: &Table) { let table = 0; (table.make)().read(); }";
    std::fs::write(root.join("src/lib.rs"), source).expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert!(
        index
            .symbol_view()
            .expect("symbols")
            .normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some())
    );
    for from in ["/fixture#run", "/fixture#chain", "/fixture#local"] {
        for kind in [EdgeKind::Calls, EdgeKind::Reads] {
            assert!(
                owned_occurrences(&index)
                    .into_iter()
                    .any(|edge| edge.kinds[0] == kind
                        && occurrence_owner(&edge).as_str().ends_with(from)
                        && edge.target.candidate.owner.as_str().ends_with("#Item/read")),
                "missing {kind:?} {from} -> Item.read"
            );
        }
    }
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Calls
            && [
                "/fixture#unknown",
                "/fixture#shadow",
                "/fixture#method_value",
                "/fixture#private",
                "/fixture#other",
            ]
            .iter()
            .any(|from| occurrence_owner(&edge).as_str().ends_with(from))
            && edge.target.candidate.owner.as_str().ends_with("#Item/read")
    }));
    assert!(
        owned_occurrences(&index)
            .into_iter()
            .any(|edge| edge.kinds[0] == EdgeKind::Calls
                && occurrence_owner(&edge).as_str().ends_with("/fixture#other")
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("#Other/read")),
        "other field keeps its own return owner"
    );
    assert!(
        !owned_occurrences(&index)
            .into_iter()
            .any(|edge| edge.kinds[0] == EdgeKind::Reads
                && occurrence_owner(&edge)
                    .as_str()
                    .ends_with("/fixture#private")),
        "private fields stay refused outside their declaration module"
    );
}

#[test]
fn test_rust_local_traits_take_precedence_over_glob_imports() {
    // #833: local declarations hide wildcard imports in the type namespace.
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "pub struct Item; pub use std::error::Error as Bound; mod inner { use super::*; pub trait Bound { fn run(&self); } impl Bound for Item { fn run(&self) {} } } mod other { pub trait Bound {} } mod ambiguous { use crate::inner::*; use crate::other::*; impl Bound for crate::Item {} } mod conflict { use crate::other::Bound; pub trait Bound {} impl Bound for crate::Item {} }").expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert!(
        index
            .symbol_view()
            .expect("symbols")
            .normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some())
    );
    let file = index
        .files()
        .find(|file| file.path().as_str() == "src/lib.rs")
        .expect("source file");
    let declared = file
        .syntax()
        .symbols()
        .iter()
        .find(|symbol| symbol.qualified_name == "inner::Bound")
        .expect("local trait");
    assert_eq!(declared.container.as_deref(), Some("inner"));
    let source = std::fs::read_to_string(root.join("src/lib.rs")).expect("source");
    assert_eq!(
        &source[usize::try_from(declared.item_range.start).expect("start")
            ..usize::try_from(declared.item_range.end).expect("end")],
        "pub trait Bound { fn run(&self); }"
    );
    for (kind, from, to) in [
        (EdgeKind::Implements, "/fixture#Item", "/inner#Bound"),
        (EdgeKind::Overrides, "#Item/run", "/inner#Bound/run"),
    ] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == kind
                    && occurrence_owner(&edge).as_str().ends_with(from)
                    && edge.target.candidate.owner.as_str().ends_with(to)),
            "missing {kind:?} {from} -> {to}"
        );
    }
    assert_eq!(
        index
            .static_uses()
            .filter(|row| row.kind == EdgeKind::Implements)
            .count(),
        1
    );
}

#[test]
fn test_rust_tuple_impls_keep_structural_identities_and_calls() {
    // #835: tuple owners preserve order and do not become element impls.
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    std::fs::write(root.join("src/lib.rs"), "pub trait Pair { fn total(&self) -> usize; } impl Pair for (usize, u8) { fn total(&self) -> usize { 1 } } impl Pair for (u8, usize) { fn total(&self) -> usize { 2 } } impl Pair for (usize,) { fn total(&self) -> usize { 3 } } impl Pair for () { fn total(&self) -> usize { 4 } } pub fn one(value: &(usize,)) -> usize { value.total() } pub fn unit(value: &()) -> usize { value.total() } pub fn use_pair(value: &(usize, u8)) -> usize { value.total() } pub fn reverse(value: &(u8, usize)) -> usize { value.total() } pub fn denied(value: usize) { value.total(); }").expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    for record in index
        .symbol_view()
        .expect("symbols")
        .normalized_graph()
        .records()
    {
        assert!(record.identity().is_some(), "missing identity: {record:?}");
    }
    assert_eq!(
        owned_occurrences(&index)
            .into_iter()
            .filter(|edge| edge.kinds[0] == EdgeKind::Implements
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("/fixture#Pair"))
            .count(),
        4
    );
    assert_eq!(
        owned_occurrences(&index)
            .into_iter()
            .filter(|edge| edge.kinds[0] == EdgeKind::Overrides
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("#Pair/total"))
            .count(),
        4
    );
    for from in [
        "/fixture#use_pair",
        "/fixture#reverse",
        "/fixture#one",
        "/fixture#unit",
    ] {
        assert!(
            owned_occurrences(&index)
                .into_iter()
                .any(|edge| edge.kinds[0] == EdgeKind::Calls
                    && occurrence_owner(&edge).as_str().ends_with(from)
                    && edge.target.candidate.owner.as_str().ends_with("/total")),
            "missing tuple call from {from}"
        );
    }
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Calls
            && occurrence_owner(&edge)
                .as_str()
                .ends_with("/fixture#denied")
    }));
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Implements
            && ["/fixture#usize", "/fixture#u8"]
                .iter()
                .any(|suffix| occurrence_owner(&edge).as_str().ends_with(suffix))
    }));
}

#[test]
fn test_rust_multiline_member_reads_keep_captured_receiver_ranges() {
    // #832: member reads use the same authored receiver as their calls.
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::create_dir(root.join("src")).expect("source directory");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
    )
    .expect("manifest");
    let source = "pub struct Item; pub struct Next; impl Item { pub fn next(self) -> Next { Next } } impl Next { pub fn read(self) -> usize { 1 } } pub struct Table { pub make: fn() -> Item } pub fn run(table: &Table) -> usize { (table.make)() /* first */\n .next() /* second */\n .read() } pub fn denied(table: &Table) { let table = 0; (table.make)() /* shadow */\n .next() /* shadow */\n .read(); }";
    std::fs::write(root.join("src/lib.rs"), source).expect("source");
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    assert!(
        index
            .symbol_view()
            .expect("symbols")
            .normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some())
    );
    let file = index
        .files()
        .find(|file| file.path().as_str() == "src/lib.rs")
        .expect("source file");
    let facts = file.syntax().static_facts().expect("static facts");
    let text = |range: rift_syntax::ByteRange| {
        &source
            [usize::try_from(range.start).expect("start")..usize::try_from(range.end).expect("end")]
    };
    let call = facts.calls().iter().find(|call| matches!(call.callee, rift_syntax::StaticCallee::Member { member, .. } if text(member) == "read") && text(call.range).contains("/* second */")).expect("captured member call");
    let rift_syntax::StaticCallee::Member { receiver, .. } = call.callee else {
        unreachable!("member call");
    };
    assert_eq!(text(receiver), "(table.make)() /* first */\n .next()");
    for (target, read) in [
        ("#Item/next", "(table.make)() /* first */\n .next"),
        (
            "#Next/read",
            "(table.make)() /* first */\n .next() /* second */\n .read",
        ),
    ] {
        for kind in [EdgeKind::Calls, EdgeKind::Reads] {
            let edge = owned_occurrences(&index)
                .into_iter()
                .find(|edge| {
                    edge.kinds[0] == kind
                        && occurrence_owner(edge).as_str().ends_with("/fixture#run")
                        && edge.target.candidate.owner.as_str().ends_with(target)
                })
                .unwrap_or_else(|| panic!("missing {kind:?} -> {target}"));
            let expected = if kind == EdgeKind::Calls {
                format!("{read}()")
            } else {
                read.to_owned()
            };
            let range = occurrence_support::binding(&edge.source).range();
            assert_eq!(
                &source[usize::try_from(range.start()).expect("start")
                    ..usize::try_from(range.end()).expect("end")],
                expected
            );
        }
    }
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        occurrence_owner(&edge)
            .as_str()
            .ends_with("/fixture#denied")
            && matches!(edge.kinds[0], EdgeKind::Calls | EdgeKind::Reads)
    }));
}

fn fixture_index(manifest: &str, files: &[(&str, &str)]) -> (tempfile::TempDir, WorkspaceIndex) {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path();
    std::fs::write(root.join("Cargo.toml"), manifest).expect("manifest");
    for (path, source) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("source directory");
        std::fs::write(path, source).expect("source");
    }
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    (directory, index)
}

#[test]
fn test_rust_unreached_files_leave_identity_coverage_complete() {
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[
            ("src/lib.rs", "pub fn finish() {}"),
            ("fixtures/orphan.rs", "pub fn stray() {}"),
        ],
    );
    let view = index.symbol_view().expect("symbols");
    let orphan = view
        .files()
        .find(|file| file.path().as_str() == "fixtures/orphan.rs")
        .expect("orphan remains captured");
    assert_eq!(orphan.syntax().symbols().len(), 1);
    assert!(view.symbol_fqdn_at(orphan.path(), 0).is_none());
    assert!(
        index
            .identity_coverage_complete(orphan.syntax().language())
            .expect("coverage"),
        "an unreached declaration has no library identity to establish"
    );
}

#[test]
fn test_rust_orphan_exemption_preserves_other_language_identity_gaps() {
    for (path, language, source) in [
        (
            "main.cjs",
            "javascript",
            "function run() {} exports.run = function run() { run(); }; run();",
        ),
        (
            "index.ts",
            "typescript",
            "export const Broken = { value: (globalThis as any)?.value ?? }",
        ),
    ] {
        let (_directory, index) = fixture_index(
            PLAIN_MANIFEST,
            &[
                ("src/lib.rs", "pub fn finish() {}"),
                ("fixtures/orphan.rs", "pub fn stray() {}"),
                (path, source),
            ],
        );
        let rust = rift_protocol::read::Language::from_identity_segment("rust").expect("Rust");
        let language =
            rift_protocol::read::Language::from_identity_segment(language).expect("language");
        let view = index.symbol_view().expect("symbols");
        assert!(index.identity_coverage_complete(&rust).expect("coverage"));
        assert!(view.identity_coverage_complete(&rust));
        assert!(
            !index
                .identity_coverage_complete(&language)
                .expect("coverage")
        );
        assert!(!view.identity_coverage_complete(&language));
    }
}

#[test]
fn test_rust_unreached_parse_error_keeps_identity_coverage_incomplete() {
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[
            ("src/lib.rs", "pub fn finish() {}"),
            ("fixtures/orphan.rs", "pub fn stray( {}"),
        ],
    );
    let rust = rift_protocol::read::Language::from_identity_segment("rust").expect("Rust");
    assert!(!index.identity_coverage_complete(&rust).expect("coverage"));
    assert!(
        !index
            .symbol_view()
            .expect("symbols")
            .identity_coverage_complete(&rust)
    );
}

#[test]
fn test_rust_reached_files_with_unestablished_records_keep_identity_coverage_incomplete() {
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[
            ("src/lib.rs", "pub fn finish() {} mod reached;"),
            ("src/reached.rs", "pub fn stray( {}"),
            ("fixtures/orphan.rs", "pub fn stray() {}"),
        ],
    );
    let view = index.symbol_view().expect("symbols");
    let reached = view
        .files()
        .find(|file| file.path().as_str() == "src/reached.rs")
        .expect("library module");
    assert!(!reached.syntax().symbols().is_empty());
    assert!(reached.syntax().left_out_symbols().is_empty());
    assert!(
        index
            .warnings()
            .iter()
            .all(|warning| !warning.leaves_inventory_partial()),
        "coverage is incomplete because of the record, not missing inventory"
    );
    assert!(
        (0..reached.syntax().symbols().len())
            .any(|position| view.symbol_fqdn_at(reached.path(), position).is_none()),
        "the library module retains an unestablished record"
    );
    assert!(
        !index
            .identity_coverage_complete(reached.syntax().language())
            .expect("coverage"),
        "reached declarations still require an established identity"
    );
}

#[test]
fn test_rust_parent_path_modules_have_complete_identity_coverage() {
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[
            ("src/lib.rs", "#[path = \"../x.rs\"] mod x;"),
            ("x.rs", "pub struct Hidden;"),
        ],
    );
    let view = index.symbol_view().expect("symbols");
    let reached = view
        .files()
        .find(|file| file.path().as_str() == "x.rs")
        .expect("module file");
    assert_eq!(
        view.symbol_fqdn_at(reached.path(), 0)
            .expect("declaration")
            .as_str(),
        "rift://symbol/rust/fixture/x#Hidden"
    );
    assert!(
        index
            .identity_coverage_complete(reached.syntax().language())
            .expect("coverage")
    );
}

#[test]
fn test_rust_included_files_keep_identity_coverage_incomplete() {
    assert_hidden_library_file_keeps_coverage_incomplete("include!(\"x.rs\");", "src/x.rs");
}

#[test]
fn test_rust_error_subtree_modules_keep_identity_coverage_incomplete() {
    assert_hidden_library_file_keeps_coverage_incomplete("unknown! { mod x;\n", "src/x.rs");
}

fn assert_hidden_library_file_keeps_coverage_incomplete(library: &str, path: &str) {
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[("src/lib.rs", library), (path, "pub struct Hidden;")],
    );
    let view = index.symbol_view().expect("symbols");
    let hidden = view
        .files()
        .find(|file| file.path().as_str() == path)
        .expect("hidden library file");
    assert!(!hidden.syntax().symbols().is_empty());
    assert!(view.symbol_fqdn_at(hidden.path(), 0).is_none());
    assert!(
        !index
            .identity_coverage_complete(hidden.syntax().language())
            .expect("coverage"),
        "a library file hidden by unresolved traversal still requires identities"
    );
}

fn has_edge(index: &WorkspaceIndex, kind: EdgeKind, from: &str, to: &str) -> bool {
    owned_occurrences(index).into_iter().any(|edge| {
        edge.kinds[0] == kind
            && occurrence_owner(&edge).as_str().ends_with(from)
            && edge.target.candidate.owner.as_str().ends_with(to)
    })
}

#[test]
fn test_rust_alternative_path_modules_keep_every_declaration_identity() {
    // Each alternative has its own declarations and can refer to them from its body.
    let manifest = "[package]\nname='fixture'\nversion='0.1.0'\n[features]\nalternate=[]\n";
    let library = "#[cfg(feature = \"alternate\")]\n#[path = \"other.rs\"]\nmod imp;\n#[cfg(not(feature = \"alternate\"))]\n#[path = \"default.rs\"]\nmod imp;\n#[cfg(not(feature = \"alternate\"))]\n#[path = \"first.rs\"]\nmod pick;\n#[cfg(feature = \"alternate\")]\n#[path = \"second.rs\"]\nmod pick;\npub mod item { pub struct Item; }\npub fn run() -> u8 { imp::read() + pick::read() }\n";
    let module =
        "pub struct Item { pub value: u8 }\npub fn read() -> u8 { Item { value: 1 }.value }\n";
    let (_directory, index) = fixture_index(
        manifest,
        &[
            ("src/lib.rs", library),
            ("src/other.rs", module),
            ("src/default.rs", module),
            ("src/first.rs", module),
            ("src/second.rs", module),
        ],
    );
    let view = index.symbol_view().expect("symbols");
    for record in view.normalized_graph().records() {
        assert!(record.identity().is_some(), "missing identity: {record:?}");
    }
    let language = view
        .files()
        .next()
        .expect("file")
        .syntax()
        .language()
        .clone();
    assert!(
        index
            .identity_coverage_complete(&language)
            .expect("coverage")
    );
    for file in [
        "src/other.rs",
        "src/default.rs",
        "src/first.rs",
        "src/second.rs",
    ] {
        let declared = view
            .files()
            .find(|candidate| candidate.path().as_str() == file)
            .expect("module file");
        let symbols = declared.syntax().symbols();
        assert!(!symbols.is_empty(), "{file}");
        assert!(
            (0..symbols.len())
                .all(|position| view.symbol_fqdn_at(declared.path(), position).is_some()),
            "{file} declarations lack identities"
        );
    }
    for (from, to) in [
        ("/fixture#run", "/imp#read"),
        ("/fixture#run", "/pick#read"),
    ] {
        assert!(
            has_edge(&index, EdgeKind::Calls, from, to),
            "missing {from} -> {to}"
        );
    }
    check_alternative_sites(&index);
}

fn check_alternative_sites(index: &WorkspaceIndex) {
    let edges = owned_occurrences(index);
    // Both files contain the same code. Each constructor, field use and
    // containment site must select the declaration from its own file.
    let internal = |path: &str| {
        let mut rows = edges
            .iter()
            .filter(|edge| occurrence_support::path(&edge.source) == path)
            .map(|edge| {
                let target = edge.target.source.as_ref().expect("local declaration");
                assert_eq!(occurrence_support::path(target), path, "{edge:?}");
                let site = occurrence_support::binding(&edge.source).range();
                (
                    edge.kinds[0],
                    site.start(),
                    site.end(),
                    occurrence_owner(edge).as_str(),
                    edge.target.candidate.owner.as_str(),
                )
            })
            .collect::<Vec<_>>();
        rows.sort_unstable();
        rows
    };
    for (name, selected, alternative) in [
        ("imp", "src/default.rs", "src/other.rs"),
        ("pick", "src/first.rs", "src/second.rs"),
    ] {
        let rows = internal(selected);
        assert_eq!(internal(alternative), rows);
        let item = format!("rift://symbol/rust/fixture/{name}#Item");
        let value = format!("{item}/value");
        assert_eq!(
            rows.iter()
                .filter(|(kind, _, _, from, to)| {
                    *kind == EdgeKind::Contains && *from == item && *to == value
                })
                .count(),
            1
        );
        assert!(
            rows.iter()
                .any(|(kind, _, _, _, to)| *kind == EdgeKind::Calls && *to == item)
        );
    }
    assert!(edges.iter().all(|edge| {
        !edge.target.candidate.owner.as_str().ends_with("/item#Item")
            || edge.kinds[0] == EdgeKind::Contains
    }));
}

const PLAIN_MANIFEST: &str = "[package]\nname='fixture'\nversion='0.1.0'\n";

#[test]
fn test_rust_reference_receivers_reach_the_referent_members() {
    // A method of an impl for `&mut Reader` reaches `Reader`'s methods and fields
    // through its receiver. `both` follows the probing order: the implementation's `&self`
    // method (receiver `&&mut Reader`) comes before `Reader`'s `&self` method after a
    // dereference. `Other::step` and the unknown `missing` are never targets.
    let source = "pub trait Visit { fn visit(self) -> u8; fn both(&self) -> u8; }\npub struct Reader { pub count: u8 }\npub struct Other { pub count: u8 }\nimpl Reader { fn step(&mut self) -> u8 { self.count } fn both(&self) -> u8 { 0 } }\nimpl Other { fn step(&self) -> u8 { self.count } }\nimpl<'a> Visit for &'a mut Reader {\n    fn visit(self) -> u8 { self.step() + self.count + self.both() + self.missing() }\n    fn both(&self) -> u8 { 1 }\n}\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    for (kind, to) in [
        (EdgeKind::Calls, "#Reader/step"),
        (EdgeKind::Reads, "#Reader/step"),
        (EdgeKind::Reads, "#Reader/count"),
        (EdgeKind::Calls, "#&mut%20Reader/both"),
    ] {
        assert!(
            has_edge(&index, kind, "/visit", to),
            "missing {kind:?} visit -> {to}"
        );
    }
    let visit_targets = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            occurrence_owner(edge).as_str().ends_with("/visit")
                && matches!(edge.kinds[0], EdgeKind::Calls | EdgeKind::Reads)
        })
        .map(|edge| edge.target.candidate.owner.as_str().to_owned())
        .collect::<Vec<_>>();
    assert!(
        visit_targets
            .iter()
            .all(|to| to.ends_with("/fixture#Reader/step")
                || to.ends_with("/fixture#Reader/count")
                || to.ends_with("/fixture#&mut%20Reader/both")),
        "{visit_targets:?}"
    );
}

#[test]
fn test_rust_associated_types_stay_outside_lexical_scope() {
    // `Error` in a method signature names the module item; only `Self::Error` names the
    // implementation's associated type.
    let source = "pub struct Error;\npub trait Source { type Error; fn read(&self) -> Result<u8, Self::Error>; fn other(&self) -> Self::Error; }\npub struct Item;\nimpl Source for Item {\n    type Error = Error;\n    fn read(&self) -> Result<u8, Error> { Err(Error) }\n    fn other(&self) -> Self::Error { Error }\n}\npub fn local() { struct Error; let _value: Error = Error; }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    let types = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| edge.kinds[0] == EdgeKind::HasType)
        .map(|edge| {
            (
                occurrence_owner(&edge).as_str().to_owned(),
                edge.target.candidate.owner.as_str().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    let read = types
        .iter()
        .filter(|(from, _)| from.ends_with("/read") && !from.contains("#Source/"))
        .map(|(_, to)| to.as_str())
        .collect::<Vec<_>>();
    assert!(
        read.iter().any(|to| to.ends_with("/fixture#Error")),
        "{types:?}"
    );
    assert!(
        !read.iter().any(|to| {
            let identity = SymbolAddress::parse(to).expect("identity");
            identity
                .path()
                .declarations()
                .last()
                .is_some_and(|name| name == "Error")
                && !to.ends_with("/fixture#Error")
        }),
        "{types:?}"
    );
    assert!(
        types
            .iter()
            .any(|(from, to)| from.ends_with("#local") && to.ends_with("#local/Error")),
        "{types:?}"
    );
}

#[test]
fn test_rust_inactive_alternative_modules_are_never_endpoints() {
    // `pub use self::imp::Write` names `std::io` under the default feature; the inactive
    // `#[path]` alternative is not a local endpoint for implementations or type uses.
    let manifest =
        "[package]\nname='fixture'\nversion='0.1.0'\n[features]\ndefault=['std']\nstd=[]\n";
    let io = "pub use self::imp::Write;\npub use self::local::Flush;\n#[cfg(not(feature = \"std\"))]\n#[path = \"core.rs\"]\nmod imp;\n#[cfg(feature = \"std\")]\nuse std::io as imp;\n#[cfg(feature = \"std\")]\nmod local;\n";
    let library = "pub mod io;\npub struct Sink;\nimpl io::Write for Sink { fn write(&mut self, _: &[u8]) -> std::io::Result<usize> { Ok(0) } fn flush(&mut self) -> std::io::Result<()> { Ok(()) } }\nimpl io::Flush for Sink { fn flush(&mut self) {} }\npub fn run(_writer: &mut dyn io::Write, _flush: &dyn io::Flush) {}\n";
    let (_directory, index) = fixture_index(
        manifest,
        &[
            ("src/lib.rs", library),
            ("src/io/mod.rs", io),
            (
                "src/io/core.rs",
                "pub trait Write { fn write(&mut self, buf: &[u8]) -> usize; fn flush(&mut self); }\n",
            ),
            (
                "src/io/local.rs",
                "pub trait Flush { fn flush(&mut self); }\n",
            ),
        ],
    );
    assert!(has_edge(
        &index,
        EdgeKind::Implements,
        "/fixture#Sink",
        "/local#Flush"
    ));
    assert!(has_edge(
        &index,
        EdgeKind::HasType,
        "/fixture#run",
        "/local#Flush"
    ));
    let in_alternative = |id: &rift_protocol::identity::SymbolAddress| {
        SymbolAddress::parse(id.as_str())
            .expect("identity")
            .path()
            .module()
            .iter()
            .any(|part| part == "imp")
    };
    // The module declaration belongs to io even in a disabled branch.
    // No use of Write in the selected build may resolve through that declaration.
    let mut declarations = 0;
    for edge in owned_occurrences(&index) {
        if in_alternative(&edge.target.candidate.owner) && !in_alternative(occurrence_owner(&edge))
        {
            assert_eq!(edge.kinds, [EdgeKind::Contains]);
            assert_eq!(
                occurrence_owner(&edge).as_str(),
                "rift://symbol/rust/fixture/io"
            );
            assert_eq!(
                edge.target.candidate.owner.as_str(),
                "rift://symbol/rust/fixture/io/imp"
            );
            assert_eq!(occurrence_support::path(&edge.source), "src/io/mod.rs");
            declarations += 1;
        }
    }
    assert_eq!(declarations, 1);
}

#[test]
fn test_rust_enclosing_trait_implementation_selects_its_member() {
    // Inside `impl t::A for Error`, `Error::make` names A's member even though `t::B` also
    // gives `Error` a `make`. Only B is in scope in the outside module.
    let source = "pub mod t { pub trait A { fn make(value: u8) -> Self; fn wrap(value: u8) -> Self; } pub trait B { fn make(value: u8) -> Self; } }\npub struct Error;\nimpl t::A for Error { fn make(_: u8) -> Self { Error } fn wrap(value: u8) -> Self { Error::make(value) } }\nimpl t::B for Error { fn make(_: u8) -> Self { Error } }\nmod outside { use super::t::B; pub fn build() -> super::Error { super::Error::make(1) } }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "#Error/wrap",
        "#Error/make@trait(t::A)"
    ));
    let calls = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            edge.kinds[0] == EdgeKind::Calls
                && occurrence_owner(edge).as_str().ends_with("/outside#build")
        })
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0]
            .target
            .candidate
            .owner
            .as_str()
            .ends_with("#Error/make@trait(t::B)")
    );
}

#[test]
fn test_rust_struct_expressions_name_body_local_structs_first() {
    let source = "pub struct Adapter { pub value: u8 }\npub fn collect() -> u8 { struct Adapter { value: u8 } let adapter = Adapter { value: 1 }; adapter.value }\npub fn module_level() -> u8 { Adapter { value: 2 }.value }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#collect",
        "#collect/Adapter"
    ));
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#module_level",
        "/fixture#Adapter"
    ));
    assert!(!has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#collect",
        "/fixture#Adapter"
    ));
}

#[test]
fn test_rust_trait_path_calls_select_the_argument_implementation() {
    // `fmt::Display::fmt(&self.inner, f)` names the Display implementation of the first
    // argument's type; a trait the argument type does not implement, or an unknown
    // argument, stays unresolved.
    let source = "use std::fmt;\npub struct Inner;\npub struct Reader { pub inner: Inner }\nimpl fmt::Display for Inner { fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result { Ok(()) } }\nimpl fmt::Debug for Inner { fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result { Ok(()) } }\nimpl fmt::Display for Reader { fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { fmt::Display::fmt(&self.inner, f) } }\nimpl Reader {\n    pub fn debug(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { fmt::Debug::fmt(&(self.inner), f) }\n    pub fn pointer(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { fmt::Pointer::fmt(&self.inner, f) }\n    pub fn unknown(&self, value: u8, f: &mut fmt::Formatter<'_>) -> fmt::Result { fmt::Display::fmt(&value, f) }\n}\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "#Reader/fmt",
        "#Inner/fmt@trait(std::fmt::Display)"
    ));
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "#Reader/debug",
        "#Inner/fmt@trait(std::fmt::Debug)"
    ));
    // No local implementation answers them; the trait method itself is a standard-library
    // target (D23), spelled through `use std::fmt`.
    for (from, spelled) in [
        ("#Reader/pointer", "rift://symbol/rust/std/fmt#Pointer/fmt"),
        ("#Reader/unknown", "rift://symbol/rust/std/fmt#Display/fmt"),
    ] {
        let calls = owned_occurrences(&index)
            .into_iter()
            .filter(|edge| {
                edge.kinds[0] == EdgeKind::Calls && occurrence_owner(edge).as_str().ends_with(from)
            })
            .map(|edge| edge.target.candidate.owner.as_str().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(calls, [spelled], "{from}");
    }
}

#[test]
fn test_rust_reference_receivers_follow_the_probing_order() {
    // In `impl Source for &Value`, `self.read()` (self: &Value) selects the reference
    // implementation's by-value `read` before `Value`'s by-value `read`; `self.peek()` finds
    // `Value`'s `&self` method first.
    let source = "pub trait Source { fn read(self) -> u8; fn copy(self) -> u8; }\npub struct Value;\nimpl Value { pub fn peek(&self) -> u8 { 0 } }\nimpl Source for Value { fn read(self) -> u8 { 1 } fn copy(self) -> u8 { self.read() } }\nimpl<'a> Source for &'a Value { fn read(self) -> u8 { self.peek() } fn copy(self) -> u8 { self.read() } }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    let calls = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| edge.kinds[0] == EdgeKind::Calls)
        .map(|edge| {
            (
                occurrence_owner(&edge).as_str().to_owned(),
                edge.target.candidate.owner.as_str().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    let reference_copy = calls
        .iter()
        .filter(|(from, _)| from.ends_with("/copy") && from.contains('&'))
        .map(|(_, to)| to.as_str())
        .collect::<Vec<_>>();
    assert_eq!(reference_copy.len(), 1, "{calls:?}");
    assert!(
        reference_copy[0].contains('&') && reference_copy[0].ends_with("/read"),
        "{calls:?}"
    );
    assert!(
        calls.iter().any(|(from, to)| from.ends_with("/read")
            && from.contains('&')
            && to.ends_with("#Value/peek")),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|(from, to)| from.ends_with("#Value/copy") && to.ends_with("#Value/read")),
        "{calls:?}"
    );
}

#[test]
fn test_rust_reference_receivers_see_implementations_in_other_modules() {
    // `self: &Map` in a module other than the one implementing `Walk for &Map` still finds
    // that implementation's by-value `walk` before `Map`'s by-value `walk`.
    let source = "pub trait Walk { fn walk(self) -> u8; }\npub struct Map;\nimpl Walk for Map { fn walk(self) -> u8 { 1 } }\nimpl<'a> Walk for &'a Map { fn walk(self) -> u8 { 2 } }\npub mod de {\n    pub trait Read { fn read(self) -> u8; }\n    impl<'a> Read for &'a super::Map { fn read(self) -> u8 { use super::Walk; self.walk() } }\n}\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    let targets = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            edge.kinds[0] == EdgeKind::Calls && occurrence_owner(edge).as_str().ends_with("/read")
        })
        .map(|edge| edge.target.candidate.owner.as_str().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(targets.len(), 1, "{targets:?}");
    assert!(targets[0].ends_with("/fixture#&Map/walk"), "{targets:?}");
}

#[test]
fn test_rust_closure_parameter_patterns_bind_their_names() {
    // `|Item { value, .. }|` binds `value` in the closure; the struct expression inside
    // still names `Item`. A pattern name shadows a module function of that name, and a
    // tuple struct pattern does not bind its own type name.
    let source = "pub struct Item { pub value: u8, pub key: u8 }\npub struct Wrapper(pub u8);\npub fn helper() -> u8 { 1 }\npub fn value() -> u8 { 2 }\npub fn convert(items: Vec<Item>) -> Vec<Item> { items.into_iter().map(|Item { value, .. }| Item { value, key: 0 }).collect() }\npub fn shadow(pairs: Vec<(fn() -> u8, u8)>) -> Vec<u8> { pairs.into_iter().map(|(helper, _)| helper()).collect() }\npub fn shorthand(items: Vec<Item>) -> u8 { let Item { value, .. } = items[0]; value; 0 }\npub fn wrap(items: Vec<Wrapper>) -> Vec<Wrapper> { items.into_iter().map(|Wrapper(inner)| Wrapper(inner)).collect() }\npub fn mutable(items: Vec<u8>) -> Vec<u8> { items.into_iter().map(|mut item| { item += helper(); item }).collect() }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    for (from, to) in [
        ("/fixture#convert", "/fixture#Item"),
        ("/fixture#wrap", "/fixture#Wrapper"),
        ("/fixture#mutable", "/fixture#helper"),
    ] {
        assert!(
            has_edge(&index, EdgeKind::Calls, from, to),
            "missing {from} -> {to}"
        );
    }
    assert!(!has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#shadow",
        "/fixture#helper"
    ));
    assert!(!has_edge(
        &index,
        EdgeKind::Reads,
        "/fixture#shorthand",
        "/fixture#value"
    ));
}

#[test]
fn test_rust_tuple_struct_constructors_are_calls() {
    // `Wrapper(1)` calls the tuple struct's constructor; a body-local tuple struct shadows the
    // module one, and a local value of that name is not a constructor.
    let source = "pub struct Wrapper(pub u8);\npub fn build() -> Wrapper { Wrapper(1) }\npub fn local() -> u8 { struct Wrapper(u8); let inner = Wrapper(2); inner.0 }\npub fn value(make: fn(u8) -> u8) -> u8 { let Wrapper = make; Wrapper(3) }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#build",
        "/fixture#Wrapper"
    ));
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#local",
        "#local/Wrapper"
    ));
    assert!(!has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#local",
        "/fixture#Wrapper"
    ));
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Calls
            && occurrence_owner(&edge).as_str().ends_with("/fixture#value")
    }));
}

/// The conditional item chain macro as the cfg-if crate defines it, copied into a crate.
const CONDITIONAL_CHAIN_MACRO: &str = "// Copied from the cfg-if crate.\n#[allow(unused_macro_rules)]\nmacro_rules! cfg_if {\n    ($(\n        if #[cfg($($meta:meta),*)] { $($it:item)* }\n    ) else * else {\n        $($it2:item)*\n    }) => {\n        cfg_if! {\n            @__items\n            () ;\n            $( ( ($($meta),*) ($($it)*) ), )*\n            ( () ($($it2)*) ),\n        }\n    };\n    (\n        if #[cfg($($i_met:meta),*)] { $($i_it:item)* }\n        $(\n            else if #[cfg($($e_met:meta),*)] { $($e_it:item)* }\n        )*\n    ) => {\n        cfg_if! {\n            @__items\n            () ;\n            ( ($($i_met),*) ($($i_it)*) ),\n            $( ( ($($e_met),*) ($($e_it)*) ), )*\n            ( () () ),\n        }\n    };\n    (@__items ($($not:meta,)*) ; ) => {};\n    (@__items ($($not:meta,)*) ; ( ($($m:meta),*) ($($it:item)*) ), $($rest:tt)*) => {\n        cfg_if! { @__apply cfg(all($($m,)* not(any($($not),*)))), $($it)* }\n        cfg_if! { @__items ($($not,)* $($m,)*) ; $($rest)* }\n    };\n    (@__apply $m:meta, $($it:item)*) => {\n        $(#[$m] $it)*\n    };\n}\n";

#[test]
fn test_rust_modules_declared_by_a_conditional_chain_keep_identities() {
    // `mod` items in the branches of a local conditional item chain declare modules: every
    // file keeps its identities, and only the branch the configuration selects contributes
    // resolved facts. An unknown condition admits no branch after it; an invocation of a
    // macro that is not defined locally declares nothing.
    let manifest = "[package]\nname='fixture'\nversion='0.1.0'\n[features]\nalt=[]\n";
    let library =
        "#[macro_use]\nmod macros;\nmod group;\nmod chain;\nmod other;\npub fn run() -> u8 { 0 }\n";
    let group = "cfg_if! {\n    if #[cfg(feature = \"alt\")] {\n        mod alt;\n        use alt as imp;\n    } else {\n        mod base;\n        use base as imp;\n    }\n}\n";
    let chain = "cfg_if! {\n    if #[cfg(custom)] {\n        mod first;\n    } else if #[cfg(feature = \"alt\")] {\n        mod second;\n    } else {\n        mod third;\n    }\n}\n";
    let other = "undefined! {\n    if #[cfg(feature = \"alt\")] {\n        mod absent;\n    }\n}\npub fn plain() -> u8 { 1 }\n";
    let module =
        "pub struct Item { pub value: u8 }\npub fn read() -> u8 { Item { value: 1 }.value }\n";
    let files = [
        ("src/lib.rs", library),
        ("src/macros.rs", CONDITIONAL_CHAIN_MACRO),
        ("src/group/mod.rs", group),
        ("src/group/alt.rs", module),
        ("src/group/base.rs", module),
        ("src/chain/mod.rs", chain),
        ("src/chain/first.rs", module),
        ("src/chain/second.rs", module),
        ("src/chain/third.rs", module),
        ("src/other.rs", other),
    ];
    let (_directory, index) = fixture_index(manifest, &files);
    let view = index.symbol_view().expect("symbols");
    for record in view.normalized_graph().records() {
        assert!(record.identity().is_some(), "missing identity: {record:?}");
    }
    let language = view
        .files()
        .next()
        .expect("file")
        .syntax()
        .language()
        .clone();
    assert!(
        index
            .identity_coverage_complete(&language)
            .expect("coverage")
    );
    for (file, _) in files
        .iter()
        .filter(|(path, _)| path.contains("/group/") || path.contains("/chain/"))
    {
        let declared = view
            .files()
            .find(|candidate| candidate.path().as_str() == *file)
            .expect("module file");
        let symbols = declared.syntax().symbols();
        assert!(
            (0..symbols.len())
                .all(|position| view.symbol_fqdn_at(declared.path(), position).is_some()),
            "{file} declarations lack identities"
        );
    }
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture/group/base#read",
        "/fixture/group/base#Item"
    ));
    check_conditional_chain_sites(&index);
}

fn check_conditional_chain_sites(index: &WorkspaceIndex) {
    let mut inactive = vec![
        "src/group/alt.rs",
        "src/chain/first.rs",
        "src/chain/second.rs",
        "src/chain/third.rs",
    ];
    let mut chain_declarations = 0;
    for edge in owned_occurrences(index) {
        // The unconditional mod chain belongs to the crate. Only its children are gated.
        if edge.target.candidate.owner.as_str() == "rift://symbol/rust/fixture/chain" {
            assert_eq!(edge.kinds, [EdgeKind::Contains]);
            assert_eq!(
                occurrence_owner(&edge).as_str(),
                "rift://symbol/rust/fixture"
            );
            assert_eq!(occurrence_support::path(&edge.source), "src/lib.rs");
            chain_declarations += 1;
            continue;
        }
        let unit = occurrence_support::binding(&edge.source).unit().to_string();
        // Each inactive file still states that Item contains value.
        if let Some(at) = inactive.iter().position(|path| unit.ends_with(path)) {
            assert_eq!(edge.kinds, [EdgeKind::Contains]);
            let owner = occurrence_owner(&edge).as_str();
            assert!(owner.ends_with("#Item"));
            assert_eq!(
                edge.target.candidate.owner.as_str(),
                format!("{owner}/value")
            );
            inactive.remove(at);
            continue;
        }
        assert!(
            !unit.ends_with("group/alt.rs") && !unit.contains("src/chain/"),
            "fact from a branch the configuration does not select: {edge:?}"
        );
        let target = SymbolAddress::parse(edge.target.candidate.owner.as_str()).expect("identity");
        assert!(
            !matches!(
                target.path().module(),
                [root, group, alt, ..] if root == "fixture" && group == "group" && alt == "alt"
            ) && !matches!(
                target.path().module(),
                [root, chain, ..] if root == "fixture" && chain == "chain"
            ),
            "endpoint in a branch the configuration does not select: {edge:?}"
        );
    }
    assert_eq!(chain_declarations, 1);
    assert!(inactive.is_empty(), "{inactive:?}");
}

#[test]
fn test_rust_reexports_of_crate_visible_items_keep_their_scope() {
    // A re-export of a `pub(crate)` or `pub(super)` item, at a visibility the item allows,
    // is followed wherever the re-exported name is visible, through nested use trees too.
    // A path from outside the re-export's own visibility stays unresolved.
    let control = "mod inner;\nmod tag;\npub(crate) use self::{inner::Helper, tag::{Open, Tag}};\npub(super) use self::inner::Shared;\npub(in crate::control) use self::inner::Local;\npub(crate) mod user;\n";
    let tag = "pub(crate) struct Tag(pub(super) u8);\nimpl Tag {\n    pub(crate) fn full(hash: u64) -> Tag { Tag(hash as u8) }\n    pub(crate) fn special(self) -> bool { self.0 == 0 }\n}\npub struct Open(pub u8);\nimpl Open {\n    pub fn full(hash: u64) -> Open { Open(hash as u8) }\n    pub fn special(self) -> bool { self.0 == 0 }\n}\n";
    let inner = "pub(crate) struct Helper;\nimpl Helper { pub(crate) fn make() -> u8 { 1 } }\npub(crate) struct Shared;\nimpl Shared { pub(crate) fn make() -> u8 { 2 } }\npub(super) struct Local;\nimpl Local { pub(super) fn make() -> u8 { 3 } }\n";
    let user = "use super::Local;\npub(crate) fn local() -> u8 { Local::make() }\n";
    let consumer = "use crate::control::{Helper, Open, Shared, Tag};\npub(crate) fn crate_visible(hash: u64, old: Tag) -> bool { Tag::full(hash); old.special() }\npub fn public(hash: u64, old: Open) -> bool { Open::full(hash); old.special() }\npub(crate) fn nested() -> u8 { Helper::make() + Shared::make() + crate::control::user::local() }\npub(crate) fn refused() -> u8 { crate::control::Local::make() }\n";
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[
            ("src/lib.rs", "mod consumer;\nmod control;\n"),
            ("src/control/mod.rs", control),
            ("src/control/tag.rs", tag),
            ("src/control/inner.rs", inner),
            ("src/control/user.rs", user),
            ("src/consumer.rs", consumer),
        ],
    );
    for (kind, from, to) in [
        (
            EdgeKind::Aliases,
            "/fixture/control#Tag",
            "/control/tag#Tag",
        ),
        (
            EdgeKind::Aliases,
            "/fixture/control#Helper",
            "/control/inner#Helper",
        ),
        (
            EdgeKind::Aliases,
            "/fixture/control#Shared",
            "/control/inner#Shared",
        ),
        (
            EdgeKind::Calls,
            "/consumer#crate_visible",
            "/control/tag#Tag/full",
        ),
        (
            EdgeKind::Calls,
            "/consumer#crate_visible",
            "/control/tag#Tag/special",
        ),
        (
            EdgeKind::Reads,
            "/consumer#crate_visible",
            "/control/tag#Tag/special",
        ),
        (
            EdgeKind::Calls,
            "/consumer#public",
            "/control/tag#Open/full",
        ),
        (
            EdgeKind::Calls,
            "/consumer#nested",
            "/control/inner#Helper/make",
        ),
        (
            EdgeKind::Calls,
            "/consumer#nested",
            "/control/inner#Shared/make",
        ),
        (
            EdgeKind::Calls,
            "/control/user#local",
            "/control/inner#Local/make",
        ),
    ] {
        assert!(
            has_edge(&index, kind, from, to),
            "missing {kind:?} {from} -> {to}"
        );
    }
    assert!(
        owned_occurrences(&index)
            .into_iter()
            .any(|edge| edge.kinds[0] == EdgeKind::Imports
                && occurrence_owner(&edge).as_str().contains("consumer")
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("/control/tag#Tag")),
        "missing import of the re-exported Tag"
    );
    assert!(!has_edge(
        &index,
        EdgeKind::Calls,
        "/consumer#refused",
        "/control/inner#Local/make"
    ));
}

#[test]
fn test_rust_match_arm_guards_keep_calls_and_reads() {
    // Calls, method calls and field reads in a match arm guard belong to the enclosing
    // function, as in the arm body. A name the arm pattern binds shadows an outer function
    // of that name in the guard.
    let source = "pub enum Kind { Special, Plain }\nimpl Kind { pub fn is_special(&self) -> bool { matches!(self, Kind::Special) } }\npub fn alpha(c: char) -> bool { c.is_ascii_alphabetic() }\npub fn shadow(_: u8) -> bool { false }\npub struct Input { pub pos: usize }\nimpl Input {\n    pub fn guard_call(&self, kind: Kind, c: char) -> bool {\n        match c {\n            'a' if alpha(c) => true,\n            '\\\\' if kind.is_special() && self.pos > 0 => true,\n            _ => false,\n        }\n    }\n    pub fn guard_shadow(&self, value: Option<fn(u8) -> bool>) -> bool {\n        match value {\n            Some(shadow) if shadow(1) => true,\n            _ => false,\n        }\n    }\n    pub fn body_call(&self, kind: Kind, c: char) -> bool {\n        match c {\n            'a' => alpha(c),\n            _ => kind.is_special(),\n        }\n    }\n}\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    for (kind, from, to) in [
        (EdgeKind::Calls, "#Input/guard_call", "/fixture#alpha"),
        (EdgeKind::Calls, "#Input/guard_call", "#Kind/is_special"),
        (EdgeKind::Reads, "#Input/guard_call", "#Kind/is_special"),
        (EdgeKind::Reads, "#Input/guard_call", "#Input/pos"),
        (EdgeKind::Calls, "#Input/body_call", "/fixture#alpha"),
        (EdgeKind::Calls, "#Input/body_call", "#Kind/is_special"),
    ] {
        assert!(
            has_edge(&index, kind, from, to),
            "missing {kind:?} {from} -> {to}"
        );
    }
    assert!(!has_edge(
        &index,
        EdgeKind::Calls,
        "#Input/guard_shadow",
        "/fixture#shadow"
    ));
}

#[test]
fn test_rust_paths_with_generic_arguments_name_the_plain_path() {
    // `Holder::<A>::new()` names the same declaration as `Holder::new()`; a local it
    // initializes keeps that type for later member calls. A qualified `<Holder<A>>::new()`
    // and a path from the crate root select the same targets.
    let source = "pub trait Array { fn size() -> usize; }\npub struct Holder<A: Array> { pub value: Option<A> }\nimpl<A: Array> Holder<A> {\n    pub const EMPTY: usize = 0;\n    pub fn new() -> Self { Holder { value: None } }\n    pub fn grow(&mut self) -> usize { 0 }\n    pub fn fresh() -> usize {\n        let mut v = Holder::<A>::new();\n        v.grow() + Holder::<A>::EMPTY\n    }\n    pub fn qualified() -> usize {\n        let mut v = <Holder<A>>::new();\n        v.grow()\n    }\n    pub fn plain() -> usize {\n        let mut v = Self::new();\n        v.grow()\n    }\n}\npub mod inner { pub struct Other; impl Other { pub fn new() -> Self { Other } } }\npub fn nested<A: Array>() -> usize { let _ = inner::Other::new(); let mut v = crate::Holder::<A>::new(); v.grow() }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    for (kind, from, to) in [
        (EdgeKind::Calls, "#Holder/fresh", "#Holder/new"),
        (EdgeKind::Calls, "#Holder/fresh", "#Holder/grow"),
        (EdgeKind::Reads, "#Holder/fresh", "#Holder/grow"),
        (EdgeKind::Calls, "#Holder/qualified", "#Holder/new"),
        (EdgeKind::Calls, "#Holder/qualified", "#Holder/grow"),
        (EdgeKind::Calls, "#Holder/plain", "#Holder/new"),
        (EdgeKind::Calls, "#Holder/plain", "#Holder/grow"),
        (EdgeKind::Calls, "/fixture#nested", "#Holder/new"),
        (EdgeKind::Calls, "/fixture#nested", "#Holder/grow"),
        (EdgeKind::Calls, "/fixture#nested", "/inner#Other/new"),
    ] {
        assert!(
            has_edge(&index, kind, from, to),
            "missing {kind:?} {from} -> {to}"
        );
    }
    assert!(!has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#nested",
        "/fixture#Holder/new/inner"
    ));
}

#[test]
fn test_rust_derived_clones_keep_the_receiver_type() {
    // `value.clone()` returns the receiver's type (`T` when it implements `Clone`, else the
    // reference `&T`), so a local it initializes keeps the type's members. A local `clone`
    // method takes precedence with its declared return. A struct expression is a value of
    // its struct.
    let source = "#[derive(Clone, Debug)]\npub struct Input { pub pos: usize }\nimpl Input {\n    pub fn step(&mut self) -> Option<char> { self.pos += 1; None }\n    pub fn cloned(&self) -> Option<char> { let mut copy = self.clone(); copy.step() }\n    pub fn argument(input: &Input) -> Option<char> { let mut copy = input.clone(); copy.step() }\n}\npub struct Plain { pub pos: usize }\nimpl Plain {\n    pub fn step(&self) -> usize { self.pos }\n    pub fn cloned(&self) -> usize { let mut copy = self.clone(); copy.step() }\n}\npub struct Other;\npub struct Custom;\nimpl Custom { pub fn clone(&self) -> Other { Other } }\nimpl Other { pub fn step(&self) -> usize { 0 } }\npub fn custom(value: &Custom) -> usize { let copy = value.clone(); copy.step() }\npub fn built() -> usize { Input { pos: 1 }.pos + Plain { pos: 2 }.step() }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    for (kind, from, to) in [
        (EdgeKind::Calls, "#Input/cloned", "#Input/step"),
        (EdgeKind::Reads, "#Input/cloned", "#Input/step"),
        (EdgeKind::Calls, "#Input/argument", "#Input/step"),
        (EdgeKind::Calls, "#Plain/cloned", "#Plain/step"),
        (EdgeKind::Calls, "/fixture#custom", "#Other/step"),
        (EdgeKind::Reads, "/fixture#built", "#Input/pos"),
        (EdgeKind::Calls, "/fixture#built", "#Plain/step"),
    ] {
        assert!(
            has_edge(&index, kind, from, to),
            "missing {kind:?} {from} -> {to}"
        );
    }
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        occurrence_owner(&edge)
            .as_str()
            .ends_with("/fixture#custom")
            && edge.kinds[0] == EdgeKind::Calls
            && edge.target.candidate.owner.as_str().ends_with("/step")
            && !edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("#Other/step")
    }));
}

#[test]
fn test_rust_typed_self_receivers_reach_the_implementation_type() {
    // `self: Box<Self>` and `self: Pin<&mut Self>` receivers are the implementation type's
    // values; a receiver typed by another type stays unresolved.
    let source = "use std::pin::Pin;\npub struct Slice { pub len: usize }\npub struct Other;\nimpl Other { pub fn into_entries(self: Box<Self>) -> usize { 0 } }\nimpl Slice {\n    pub fn into_entries(self: Box<Self>) -> usize { self.len }\n    pub fn into_keys(self: Box<Self>) -> usize { self.into_entries() }\n    pub fn pinned(self: Pin<&mut Self>) -> usize { self.len }\n    pub fn shared(&self) -> usize { self.len }\n}\npub struct Wrapper(pub Slice);\nimpl Slice { pub fn wrapped(self: Wrapper) -> usize { self.len } }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    for (kind, from, to) in [
        (EdgeKind::Calls, "#Slice/into_keys", "#Slice/into_entries"),
        (EdgeKind::Reads, "#Slice/into_keys", "#Slice/into_entries"),
        (EdgeKind::Reads, "#Slice/into_entries", "#Slice/len"),
        (EdgeKind::Reads, "#Slice/pinned", "#Slice/len"),
        (EdgeKind::Reads, "#Slice/shared", "#Slice/len"),
    ] {
        assert!(
            has_edge(&index, kind, from, to),
            "missing {kind:?} {from} -> {to}"
        );
    }
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        matches!(edge.kinds[0], EdgeKind::Calls | EdgeKind::Reads)
            && (edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("#Other/into_entries")
                || (occurrence_owner(&edge).as_str().ends_with("#Slice/wrapped")
                    && edge.target.candidate.owner.as_str().ends_with("#Slice/len")))
    }));
}

#[test]
fn test_rust_boxed_and_pinned_self_do_not_flatten_reference_impls() {
    // Rust selects the wrapper's Pick before the implementation reference's Pick.
    // Static lookup cannot distinguish the wrapper's generic instantiation at this site.
    let source = r"use std::pin::Pin;

pub struct Value;

pub trait Pick { fn pick(self) -> u8; }

impl Pick for &Value {
    fn pick(self) -> u8 { 3 }
}

impl Pick for Box<&Value> {
    fn pick(self) -> u8 { 103 }
}

impl Pick for Pin<&mut &Value> {
    fn pick(self) -> u8 { 104 }
}

pub trait Through {
    fn through(self: Box<Self>) -> u8;
    fn through_pin(self: Pin<&mut Self>) -> u8;
    fn through_reference(self: &Self) -> u8;
}

impl Through for &Value {
    fn through(self: Box<Self>) -> u8 { self.pick() }
    fn through_pin(self: Pin<&mut Self>) -> u8 { self.pick() }
    fn through_reference(self: &Self) -> u8 { self.pick() }
}
";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    let file = index
        .files()
        .find(|file| file.path().as_str() == "src/lib.rs")
        .expect("source file");
    let facts = file.syntax().static_facts().expect("authored facts");
    let starts: Vec<_> = source
        .match_indices("self.pick()")
        .map(|(start, _)| u64::try_from(start).expect("range start"))
        .collect();
    let [boxed, pinned, explicit_reference] = starts.as_slice() else {
        panic!("three physical receiver calls");
    };
    for start in [boxed, pinned, explicit_reference] {
        assert!(
            facts
                .calls()
                .iter()
                .any(|call| call.range.start == *start && call.range.end == start + 11)
        );
        assert!(
            facts
                .references()
                .iter()
                .any(|access| access.target.start == *start
                    && access.target.end == start + 9
                    && access.role == rift_core::ReferenceRole::Read)
        );
    }
    for kind in [EdgeKind::Calls, EdgeKind::Reads] {
        assert!(!owned_occurrences(&index).into_iter().any(|edge| {
            edge.kinds[0] == kind
                && [*boxed, *pinned]
                    .contains(&occurrence_support::binding(&edge.source).range().start())
        }));
        assert!(owned_occurrences(&index).into_iter().any(|edge| {
            edge.kinds[0] == kind
                && occurrence_support::binding(&edge.source).range().start() == *explicit_reference
                && occurrence_owner(&edge)
                    .as_str()
                    .ends_with("#&Value/through_reference")
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("#&Value/pick")
        }));
    }
}

#[test]
fn test_rust_paths_through_private_imports_of_a_parent_module() {
    // `use super::Bucket` names what the parent module imported as `Bucket`; the import is
    // private to the parent and its descendants. An outside path may read the visible
    // module prefix, but cannot access the imported type. A private import cycle resolves nothing.
    let source = "mod inner { pub struct Bucket { pub value: u8 } }\npub mod map {\n    use crate::inner::Bucket;\n    pub mod iter {\n        use super::Bucket;\n        pub fn new() -> u8 { Bucket { value: 1 }.value }\n    }\n}\npub mod other {\n    pub fn outside() -> u8 { crate::map::Bucket { value: 2 }.value }\n}\npub mod first { use crate::second::Loop; pub fn run() -> u8 { Loop { value: 3 }.value } }\npub mod second { use crate::first::Loop; }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    for (kind, from, to) in [
        (EdgeKind::Calls, "/map/iter#new", "/inner#Bucket"),
        (EdgeKind::Reads, "/map/iter#new", "/inner#Bucket/value"),
    ] {
        assert!(
            has_edge(&index, kind, from, to),
            "missing {kind:?} {from} -> {to}"
        );
    }
    let blocked_site_edges = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            (occurrence_owner(edge).as_str().ends_with("/other#outside")
                || occurrence_owner(edge).as_str().ends_with("/first#run"))
                && matches!(
                    edge.kinds[0],
                    EdgeKind::Calls | EdgeKind::Reads | EdgeKind::Writes
                )
        })
        .collect::<Vec<_>>();
    // Both crate and map are visible. Neither the private Bucket nor the import cycle is.
    let mut reads = blocked_site_edges
        .iter()
        .map(|edge| {
            assert_eq!(edge.kinds[0], EdgeKind::Reads);
            assert!(occurrence_owner(edge).as_str().ends_with("/other#outside"));
            let range = occurrence_support::binding(&edge.source).range();
            (
                range.start(),
                range.end(),
                edge.target.candidate.owner.as_str(),
            )
        })
        .collect::<Vec<_>>();
    reads.sort_unstable();
    let start = u64::try_from(source.find("crate::map::Bucket").expect("outside path"))
        .expect("qualifier start");
    assert_eq!(
        reads,
        [
            (start, start + 5, "rift://symbol/rust/fixture"),
            (start + 7, start + 10, "rift://symbol/rust/fixture/map"),
        ]
    );
}

#[test]
fn test_rust_type_parameter_paths_follow_their_bounds() {
    // `A::size()` names the associated function of the trait bounding `A`, inline or in a
    // where clause, never a same-name function of another trait.
    let source = "pub trait Array { fn size() -> usize; }\npub trait Other { fn size() -> usize; }\npub struct Holder<A: Array> { pub value: Option<A> }\nimpl<A: Array> Holder<A> {\n    pub fn capacity() -> usize { A::size() }\n}\npub fn generic<T: Array>() -> usize { T::size() }\npub fn bounded<T>() -> usize where T: Array { T::size() }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    for from in ["#Holder/capacity", "/fixture#generic", "/fixture#bounded"] {
        assert!(
            has_edge(&index, EdgeKind::Calls, from, "#Array/size"),
            "missing {from} -> Array.size"
        );
    }
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Calls
            && edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("#Other/size")
    }));
}

#[test]
fn test_rust_closure_parameters_and_guards_typed_by_a_generic_callee() {
    // A closure passed to a local generic function takes its parameter type from the
    // callee's `FnMut(&mut T)` bound, with `T` bound by the callee parameter declared `T`;
    // a tuple pattern takes the element of a tuple argument. A closure without a bound for
    // it, or whose `T` is not bound by a known argument, stays unresolved.
    let source = "use core::ops::{Deref, DerefMut};\npub struct Guard<T, F: FnMut(&mut T)> { value: T, dropfn: F }\nimpl<T, F: FnMut(&mut T)> Deref for Guard<T, F> { type Target = T; fn deref(&self) -> &T { &self.value } }\nimpl<T, F: FnMut(&mut T)> DerefMut for Guard<T, F> { fn deref_mut(&mut self) -> &mut T { &mut self.value } }\nimpl<T, F: FnMut(&mut T)> Drop for Guard<T, F> { fn drop(&mut self) { (self.dropfn)(&mut self.value) } }\npub fn guard<T, F: FnMut(&mut T)>(value: T, dropfn: F) -> Guard<T, F> { Guard { value, dropfn } }\npub fn unbound<T, F>(value: T, f: F) -> T { let _ = f; value }\npub struct Table { pub items: usize }\nimpl Table {\n    pub fn reset(&mut self) { self.items = 0; }\n    pub fn fill(&mut self) { self.items = 1; }\n    pub fn clear(&mut self) {\n        let mut this = guard(self, |this| this.reset());\n        this.fill();\n    }\n    pub fn tuple(&mut self) {\n        let _guard = guard((0, self), |(index, this)| { *index += 1; this.reset() });\n    }\n    pub fn loose(&mut self) {\n        let _ = unbound(self, |this: &mut Table| this.fill());\n        let _ = unbound(0, |this| this);\n        let _ = unbound(self, |this| this.reset());\n    }\n    pub fn direct(&mut self) { let this: &mut Table = self; this.reset(); }\n}\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    for (kind, from, to) in [
        (EdgeKind::Calls, "#Table/clear", "#Table/reset"),
        (EdgeKind::Reads, "#Table/clear", "#Table/reset"),
        (EdgeKind::Calls, "#Table/tuple", "#Table/reset"),
        (EdgeKind::Calls, "#Table/direct", "#Table/reset"),
    ] {
        assert!(
            has_edge(&index, kind, from, to),
            "missing {kind:?} {from} -> {to}"
        );
    }
    // `unbound` declares no `Fn*` bound for its closure parameter, and `0` has no owner.
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        occurrence_owner(&edge).as_str().ends_with("#Table/loose")
            && edge.kinds[0] == EdgeKind::Calls
            && edge
                .target
                .candidate
                .owner
                .as_str()
                .ends_with("#Table/reset")
    }));
}

#[test]
fn test_rust_optional_dependencies_are_implicit_features() {
    // An optional dependency is a feature of its name unless a feature names it with
    // `dep:`. Default features enabling it select the items under it; an optional
    // dependency only `dep:` names declares no feature, so its condition stays unknown.
    let manifest = "[package]\nname='fixture'\nversion='0.1.0'\n[dependencies]\nextra = { version = '1', optional = true }\nrenamed = { package = 'other', version = '1', optional = true }\nexplicit = { version = '1', optional = true }\nrequired = '1'\n[target.'cfg(unix)'.dependencies]\nplatform = { version = '1', optional = true }\n[features]\ndefault = ['extra', 'platform']\nuses_dep = ['dep:explicit']\n";
    let source = "#[cfg(feature = \"extra\")]\npub fn enabled() -> u8 { 1 }\n#[cfg(not(feature = \"extra\"))]\npub fn enabled() -> u8 { 2 }\n#[cfg(feature = \"platform\")]\npub fn targeted() -> u8 { 3 }\n#[cfg(feature = \"renamed\")]\npub fn renamed() -> u8 { 4 }\n#[cfg(not(feature = \"renamed\"))]\npub fn renamed() -> u8 { 5 }\n#[cfg(feature = \"explicit\")]\npub fn hidden() -> u8 { 6 }\n#[cfg(feature = \"required\")]\npub fn plain() -> u8 { 7 }\npub fn run() -> u8 { enabled() + targeted() + renamed() + hidden() + plain() }\n";
    let (_directory, index) = fixture_index(manifest, &[("src/lib.rs", source)]);
    for to in ["/fixture#enabled", "/fixture#targeted", "/fixture#renamed"] {
        assert!(
            has_edge(&index, EdgeKind::Calls, "/fixture#run", to),
            "missing run -> {to}"
        );
    }
    for to in ["/fixture#hidden", "/fixture#plain"] {
        assert!(
            !has_edge(&index, EdgeKind::Calls, "/fixture#run", to),
            "unknown condition resolved: run -> {to}"
        );
    }
}

#[test]
fn test_rust_reexports_of_dependency_items_keep_the_written_module() {
    // A `use` path whose first segment names no item of its module starts at a dependency
    // crate. A re-export chain ending at such a path keeps the written local module as the
    // import; a name the module does not bind imports nothing, and a local relative path
    // still names the local item.
    let alloc = "pub(crate) use self::inner::{Allocator, Thing};\nmod inner {\n    mod local { pub struct Thing; }\n    pub(crate) use extra::alloc::Allocator;\n    pub(crate) use local::Thing;\n}\n";
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[
            (
                "src/lib.rs",
                "mod alloc;\nmod map;\nmod other;\nmod local;\n",
            ),
            ("src/alloc.rs", alloc),
            (
                "src/map.rs",
                "use crate::alloc::Allocator;\npub fn run() {}\n",
            ),
            (
                "src/other.rs",
                "use crate::alloc::Missing;\npub fn run() {}\n",
            ),
            (
                "src/local.rs",
                "use crate::alloc::Thing;\npub fn run(_: Thing) {}\n",
            ),
        ],
    );
    assert!(has_edge(
        &index,
        EdgeKind::Imports,
        "/fixture/map",
        "/fixture/alloc"
    ));
    assert!(!has_edge(
        &index,
        EdgeKind::Imports,
        "/fixture/other",
        "/fixture/alloc"
    ));
    assert!(has_edge(
        &index,
        EdgeKind::Imports,
        "/fixture/local",
        "/alloc/inner/local#Thing"
    ));
}

#[test]
fn test_rust_target_conditions_store_facts_of_the_host_target() {
    // #859: a local workspace decides target predicates with the host target.
    let (_directory, index) = fixture_index(
        "[package]\nname='fixture'\nversion='0.1.0'\n[features]\ndefault=['std']\nstd=[]\n",
        &[(
            "src/lib.rs",
            "pub struct Item { pub value: usize }\npub fn leaf() -> usize { 1 }\nimpl Item {\n    #[cfg(feature = \"std\")]\n    pub fn by_feature(&self) -> usize { leaf() + self.value }\n    #[cfg(unix)]\n    pub fn by_unix(&self) -> usize { leaf() + self.value }\n    #[cfg(any(unix, windows, target_os = \"wasi\"))]\n    pub fn by_any_target(&self) -> usize { leaf() + self.value }\n    #[cfg(all(feature = \"std\", any(unix, windows)))]\n    pub fn by_feature_and_target(&self) -> usize { leaf() + self.value }\n    #[cfg(not(target_os = \"emscripten\"))]\n    pub fn by_not_target(&self) -> usize { leaf() + self.value }\n    #[cfg(windows)]\n    pub fn by_windows(&self) -> usize { leaf() + self.value }\n    #[cfg(all(unix, custom))]\n    pub fn by_unknown(&self) -> usize { leaf() + self.value }\n    pub fn plain(&self) -> usize { leaf() + self.value }\n}\n#[cfg(unix)]\npub fn native() -> usize { 1 }\n#[cfg(windows)]\npub fn native() -> usize { 2 }\npub fn caller() -> usize { native() }\npub fn probe(item: &Item) { item.by_feature(); item.by_unix(); item.by_any_target(); item.by_feature_and_target(); item.by_not_target(); item.by_windows(); item.by_unknown(); item.plain(); }\n",
        )],
    );
    for (method, active) in [
        ("by_feature", true),
        ("by_unix", cfg!(unix)),
        ("by_any_target", true),
        ("by_feature_and_target", true),
        ("by_not_target", true),
        ("by_windows", cfg!(windows)),
        ("by_unknown", false),
        ("plain", true),
    ] {
        let from = format!("#Item/{method}");
        for (kind, from, to) in [
            (EdgeKind::Contains, "/fixture#Item", from.as_str()),
            (EdgeKind::Calls, from.as_str(), "/fixture#leaf"),
            (EdgeKind::Reads, from.as_str(), "#Item/value"),
        ] {
            // leaf and value are available whenever the method is compiled.
            assert!(has_edge(&index, kind, from, to), "{kind:?} {from} -> {to}");
        }
        // A caller outside the condition sees only this host's methods.
        assert_eq!(
            has_edge(&index, EdgeKind::Calls, "/fixture#probe", &from),
            active,
            "{method}"
        );
    }
    assert!(
        has_edge(
            &index,
            EdgeKind::Calls,
            "/fixture#caller",
            "/fixture#native"
        ),
        "the host declaration remains a target of the unguarded caller"
    );
    let view = index.symbol_view().expect("symbols");
    assert!(
        view.normalized_graph()
            .records()
            .iter()
            .all(|record| record.identity().is_some()),
        "every declaration keeps its identity"
    );
}

/// Every stored edge of one fixture without its occurrence.
fn edge_rows(files: &[(&str, &str)]) -> std::collections::BTreeSet<(String, String, String)> {
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, files);
    owned_occurrences(&index)
        .into_iter()
        .map(|edge| {
            (
                format!("{:?}", edge.kinds[0]),
                occurrence_owner(&edge).as_str().to_owned(),
                edge.target.candidate.owner.as_str().to_owned(),
            )
        })
        .collect()
}

#[test]
fn test_rust_leading_whitespace_keeps_every_row_of_a_reexporting_file() {
    // #982: the parsed file starts at its first token and its `use` items apply to the file.
    const OTHER: &str = "pub struct Item; impl Item { pub fn read(&self) -> u8 { 1 } } pub fn leaf() {} pub trait Tr { fn t(&self); }";
    const FACADE: &str = "pub use crate::other::{leaf, Item, Tr};\npub use crate::other as renamed;\nuse crate::other::leaf as private;\nmod child;\n";
    const USER: &str = "use crate::facade::{leaf, Item, Tr};\npub fn run(x: &Item) -> u8 { leaf(); x.read() }\npub fn path() { crate::facade::leaf(); crate::facade::renamed::leaf(); }\npub struct H;\nimpl Tr for H { fn t(&self) {} }\npub fn ty(x: crate::facade::Item) -> u8 { x.read() }\n";
    const CHILD: &str = "pub fn inherited() { super::private() }\n";
    let heads = ["", "\n", "   ", "\r\n", "\n// c\n", "// c\n"];
    let module = heads.map(|head| {
        let facade = format!("{head}{FACADE}");
        edge_rows(&[
            ("src/lib.rs", "pub mod other; pub mod facade; pub mod user;"),
            ("src/other.rs", OTHER),
            ("src/facade.rs", facade.as_str()),
            ("src/facade/child.rs", CHILD),
            ("src/user.rs", USER),
        ])
    });
    let root = heads.map(|head| {
        let library =
            format!("{head}mod other; pub use other::{{leaf, Item, Tr}}; pub mod user;\n");
        edge_rows(&[
            ("src/lib.rs", library.as_str()),
            ("src/other.rs", OTHER),
            (
                "src/user.rs",
                "pub fn run(x: &crate::Item) -> u8 { crate::leaf(); x.read() }\n",
            ),
        ])
    });
    for rows in [module, root] {
        assert!(
            rows[0]
                .iter()
                .any(|(kind, _, to)| kind == "Calls" && to.ends_with("/other#leaf"))
        );
        for (head, found) in heads.iter().zip(&rows) {
            assert_eq!(found, &rows[0], "{head:?}");
        }
    }
}

#[test]
fn test_rust_leading_bom_keeps_reexports_and_original_byte_ranges() {
    const OTHER: &str = "pub struct Item;\nimpl Item { pub fn read(&self) -> u8 { 1 } }\npub fn leaf() {}\npub trait Tr { fn t(&self); }\n";
    const PUBLIC: &str =
        "pub use crate::other::{leaf, Item, Tr};\npub use crate::other as renamed;\n";
    const USER: &str = "use crate::facade::{leaf, Item, Tr};\npub fn run(x: &Item) -> u8 { leaf(); x.read() }\npub fn path() { crate::facade::leaf(); crate::facade::renamed::leaf(); }\npub struct H;\nimpl Tr for H { fn t(&self) {} }\npub fn ty(x: crate::facade::Item) -> u8 { x.read() }\n";
    let root_library = format!("pub mod other;\npub mod user;\n{PUBLIC}");
    let root_user = USER.replace("crate::facade::", "crate::");
    let private = format!(
        "{}{}",
        PUBLIC.replace("pub use", "use"),
        USER[USER.find("pub fn run").expect("first function")..].replace("crate::facade::", "")
    );
    let module_files = [
        (
            "src/lib.rs",
            "pub mod other;\npub mod facade;\npub mod user;\n",
        ),
        ("src/user.rs", USER),
    ];
    let root_files = [("src/user.rs", root_user.as_str())];
    let private_files = [("src/lib.rs", "pub mod other;\npub mod facade;\n")];
    for (path, base, files, alias_count) in [
        ("src/facade.rs", PUBLIC, module_files.as_slice(), 4),
        (
            "src/lib.rs",
            root_library.as_str(),
            root_files.as_slice(),
            4,
        ),
        (
            "src/facade.rs",
            private.as_str(),
            private_files.as_slice(),
            0,
        ),
    ] {
        let rows = ["", "\u{feff}", "\u{feff}\n"].map(|prefix| {
            let source = format!("{prefix}{base}");
            let mut files = files.to_vec();
            files.extend([("src/other.rs", OTHER), (path, source.as_str())]);
            let (_directory, index) = fixture_index(PLAIN_MANIFEST, &files);
            let prefix_bytes = u64::try_from(prefix.len()).expect("prefix bytes");
            let aliases = owned_occurrences(&index)
                .into_iter()
                .filter(|edge| edge.kinds[0] == EdgeKind::Aliases)
                .collect::<Vec<_>>();
            assert_eq!(
                aliases
                    .iter()
                    .map(|row| (
                        row.source.to_string(),
                        row.owner.as_ref().map(|owner| &owner.candidate),
                        &row.target.candidate,
                    ))
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                alias_count,
                "{path} {prefix:?}"
            );
            for alias in aliases {
                assert_eq!(occurrence_support::path(&alias.source), path);
                let range = alias.source.range().expect("alias range");
                let name = occurrence_owner(&alias)
                    .as_str()
                    .rsplit_once('#')
                    .expect("alias name")
                    .1;
                let statement = if name == "renamed" {
                    "pub use crate::other as renamed;"
                } else {
                    "pub use crate::other::{leaf, Item, Tr};"
                };
                let start = u64::try_from(source.find(statement).expect("written statement"))
                    .expect("statement start");
                assert_eq!(range.start, start, "{path} {prefix:?} {name}");
                assert_eq!(
                    range.end,
                    start + u64::try_from(statement.len()).expect("statement length")
                );
            }
            owned_occurrences(&index)
                .into_iter()
                .map(|edge| {
                    let range = edge.source.range().expect("occurrence range");
                    let unit = occurrence_support::path(&edge.source);
                    let offset = if unit == path { prefix_bytes } else { 0 };
                    (
                        edge.kinds[0],
                        occurrence_owner(&edge).as_str().to_owned(),
                        edge.target.candidate.owner.as_str().to_owned(),
                        unit.to_owned(),
                        range.start.checked_sub(offset),
                        range.end.checked_sub(offset),
                    )
                })
                .collect::<std::collections::BTreeSet<_>>()
        });
        assert_eq!(rows[1], rows[0], "{path} BOM");
        assert_eq!(rows[2], rows[0], "{path} BOM and newline");
    }
}

#[test]
fn test_rust_imports_of_a_reexporting_module_start_at_the_module() {
    // #983: the module of a file is the one its placement states, not the common parent of
    // the names it declares.
    for (library, module) in [
        ("mod other; use other::leaf;", "/fixture"),
        ("mod other; pub use other::leaf;", "/fixture"),
        ("mod other; pub use other::{leaf, Item};", "/fixture"),
        (
            "mod other; pub use other::leaf; pub fn own() {}",
            "/fixture",
        ),
        (
            "mod other; pub use std::fmt::Debug; pub use other::leaf;",
            "/fixture",
        ),
        (
            "pub mod inner { pub fn leaf() {} pub mod deep { pub use super::leaf; } }",
            "/inner/deep",
        ),
        ("pub mod other; pub mod user;", "/fixture/user"),
        ("pub mod other; pub mod implement;", "/fixture/implement"),
    ] {
        let rows = edge_rows(&[
            ("src/lib.rs", library),
            ("src/other.rs", "pub struct Item; pub fn leaf() {}"),
            ("src/user.rs", "pub use crate::other::leaf;"),
            (
                "src/implement.rs",
                "use crate::other::Item; impl Item { pub fn read(&self) {} }",
            ),
        ]);
        let importers = rows
            .iter()
            .filter(|(kind, _, _)| kind == "Imports")
            .map(|(_, from, _)| from.as_str())
            .collect::<Vec<_>>();
        assert!(!importers.is_empty(), "{library}");
        for importer in importers {
            assert!(importer.ends_with(module), "{library}: {importer}");
        }
    }
}

#[test]
fn test_rust_target_conditions_on_modules_keep_every_row_of_the_active_target() {
    // #859: each place a condition can stand, for the host target and for the other one.
    const ITEMS: [&str; 4] = [
        "pub trait Shape { fn area(&self) -> u32; }",
        "pub struct Square { side: u32 }",
        "impl Shape for Square { fn area(&self) -> u32 { helper(self.side) } }",
        "fn helper(v: u32) -> u32 { v }",
    ];
    let manifest =
        "[package]\nname='fixture'\nversion='0.1.0'\n[features]\ndefault=['std']\nstd=[]\n";
    let rows = |library: &str, module: &str| {
        let (_directory, index) =
            fixture_index(manifest, &[("src/lib.rs", library), ("src/m.rs", module)]);
        owned_occurrences(&index)
            .into_iter()
            .map(|edge| {
                (
                    edge.kinds[0],
                    occurrence_owner(&edge).as_str().to_owned(),
                    edge.target.candidate.owner.as_str().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    let module = ITEMS.join("\n");
    let (host, other) = if cfg!(windows) {
        ("windows", "unix")
    } else {
        ("unix", "windows")
    };
    let file = rows("pub mod m;", &module);
    let inline = rows(&format!("pub mod m {{ {module} }}"), "");
    let root = rows(&module, "");
    assert!(!file.is_empty() && !inline.is_empty() && !root.is_empty());
    let conditioned = |condition: &str| {
        let each = ITEMS
            .map(|item| format!("#[cfg({condition})] {item}"))
            .join("\n");
        [
            rows(&format!("#[cfg({condition})] pub mod m;"), &module),
            rows("pub mod m;", &format!("#![cfg({condition})]\n{module}")),
            rows(&format!("#[cfg({condition})] pub mod m {{ {module} }}"), ""),
            rows(&format!("#![cfg({condition})]\n{module}"), ""),
            rows(&each, ""),
        ]
    };
    for condition in [
        host.to_owned(),
        format!("any({host}, custom)"),
        "not(target_arch = \"wasm32\")".to_owned(),
        format!("all(feature = \"std\", {host})"),
    ] {
        let active = [&file, &file, &inline, &root, &root];
        for (found, expected) in conditioned(&condition).iter().zip(active) {
            assert_eq!(found, expected, "{condition}");
        }
    }
    // In each placement all sites and their targets share the condition.
    // The extra pass can add rows in a different order. Compare every copy.
    for condition in [other.to_owned(), format!("all(feature = \"std\", {other})")] {
        let expected = [&file, &file, &inline, &root, &root];
        for (mut found, reference) in conditioned(&condition).into_iter().zip(expected) {
            let mut reference = reference.clone();
            found.sort_unstable();
            reference.sort_unstable();
            assert_eq!(found, reference, "{condition}");
        }
    }
}

#[test]
fn test_rust_associated_types_come_from_their_own_implementation() {
    // Several implementations of one type declare an associated type of one name, in one file
    // and in others; `Self::Error` names the one of the enclosing implementation.
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[
            (
                "src/lib.rs",
                "pub mod parse; pub struct Fault; pub struct Id; pub trait From<T> { type Error; fn from(value: T) -> Result<Id, Self::Error>; }\nimpl From<u8> for Id { type Error = Fault; fn from(_value: u8) -> Result<Id, Self::Error> { Ok(Id) } }\n",
            ),
            (
                "src/parse.rs",
                "use crate::{Fault, From, Id};\nimpl From<u16> for Id { type Error = Fault; fn from(_value: u16) -> Result<Id, Self::Error> { Ok(Id) } }\nimpl From<u32> for Id { type Error = Fault; fn from(_value: u32) -> Result<Id, Self::Error> { Ok(Id) } }\n",
            ),
        ],
    );
    let used = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            edge.kinds[0] == EdgeKind::HasType
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .ends_with("/fixture#Id/Error")
        })
        .map(|edge| occurrence_owner(&edge).as_str().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(used.len(), 3, "{used:?}");
    assert!(used.iter().all(|from| from.ends_with("/fixture#Id/from")));
}

#[test]
fn test_rust_implementation_headers_are_contained_where_their_owner_is() {
    // A header of a foreign type is a symbol of its own module; one of a package type is a
    // contribution of that type, wherever the block stands.
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[
            (
                "src/lib.rs",
                "pub mod user; pub trait Say { fn say(&self); } pub struct Own;",
            ),
            (
                "src/user.rs",
                "pub mod deep { pub struct Inner; }\nimpl crate::Say for std::io::Empty { fn say(&self) {} }\nimpl crate::Say for crate::Own { fn say(&self) {} }\nimpl deep::Inner { pub fn read(&self) {} }\npub fn body() { impl crate::Say for &bool { fn say(&self) {} } }\n",
            ),
        ],
    );
    let contains = |from: &str, to: &str| has_edge(&index, EdgeKind::Contains, from, to);
    assert!(contains("/fixture/user", "/user#std/io/Empty"));
    assert!(contains("/user/deep", "/user/deep#Inner"));
    assert!(!contains("/fixture/user", "/user/deep#Inner"));
    assert!(!contains("/fixture/user", "/fixture#Own"));
    assert!(!owned_occurrences(&index).into_iter().any(|edge| {
        edge.kinds[0] == EdgeKind::Contains
            && occurrence_owner(&edge) == &edge.target.candidate.owner
    }));
}

/// A crate whose one unreadable place is `unread`, after or before readable items.
fn unread_fixture(first: &str, last: &str) -> (tempfile::TempDir, WorkspaceIndex) {
    let source = format!(
        "{first}\npub struct R<const A: i8, const B: i8>;\npub struct U;\nimpl U {{ pub fn k(&self) -> u32 {{ 1 }} pub fn n(&self) -> u32 {{ self.k() }} }}\nfn leaf() {{}}\npub fn f(u: U) {{ leaf(); u.k(); U::k(&u); }}\n{last}\n"
    );
    fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", &source)])
}

#[test]
fn test_rust_source_that_is_not_parsed_costs_its_own_facts_only() {
    // #1099: each place is valid Rust the grammar reports an error for, at the start or at
    // the end of the file.
    for unread in [
        "",
        "pub type H = R<-1, 2>;",
        "pub type H = R<1, -2>;",
        "pub type H = R<-1, -2>;",
        "pub fn h() -> R<-1, 2> { R }",
        "pub struct H { pub field: R<-1, 2> }",
        "impl Copied for R<-1, 2> {} pub trait Copied {}",
        "pub struct H<'a>(std::sync::Arc<dyn 'a + Fn() -> u8>);",
        "pub struct H where U: Sized;",
        "pub fn h() where (): Copy {}",
        "pub struct V; impl V { pub fn one(&self) where (): Copy {} pub fn two(&self) { leaf() } }",
        "pub fn h(#[cfg(all())] value: u8) -> u8 { value }",
        "pub fn h() { let _ = vec![1_u8].len(); }",
        "extern \"C\" { pub type Opaque; }",
    ] {
        for (first, last) in [(unread, ""), ("", unread)] {
            let (_directory, index) = unread_fixture(first, last);
            for (from, to) in [
                ("/fixture#U/n", "/fixture#U/k"),
                ("/fixture#f", "/fixture#U/k"),
                ("/fixture#f", "/fixture#leaf"),
            ] {
                assert!(
                    has_edge(&index, EdgeKind::Calls, from, to),
                    "{unread:?}: missing {from} -> {to}"
                );
            }
            if unread.starts_with("pub struct V") {
                assert!(has_edge(&index, EdgeKind::Calls, "#V/two", "/fixture#leaf"));
            }
        }
    }
}

#[test]
fn test_rust_declarations_keep_their_identity_when_a_generic_argument_is_not_parsed() {
    // #1099: the error is in the arguments of a type the declaration writes, which names
    // nothing of the declaration.
    for (unread, from, to) in [
        ("pub type H = R<-1, 2>;", "/fixture#H", "/fixture#R"),
        (
            "pub struct H { pub field: R<-1, 2> }",
            "/fixture#H/field",
            "/fixture#R",
        ),
        ("pub fn h(value: R<-1, 2>) {}", "/fixture#h", "/fixture#R"),
        ("pub fn h() -> R<1, -2> { R }", "/fixture#h", "/fixture#R"),
    ] {
        let (_directory, index) = unread_fixture(unread, "");
        assert!(
            has_edge(&index, EdgeKind::HasType, from, to),
            "{unread:?}: missing {from} -> {to}"
        );
        assert!(
            index
                .symbol_view()
                .expect("symbols")
                .normalized_graph()
                .records()
                .iter()
                .all(|record| record.identity().is_some()),
            "{unread:?}"
        );
    }
}

#[test]
fn test_rust_source_that_is_not_parsed_hides_the_names_it_can_bind() {
    // Each place can bind a name, or leaves open where the declarations after it stand.
    for (body, hidden) in [
        // The macro is read as a call whose result types `made`.
        ("let made = try!(make(u)); made.k();", "/fixture#U/k"),
        ("let made = make![u]; made.k();", "/fixture#U/k"),
        // The pattern's attribute ends the statement for the parser.
        (
            "let Held { #[cfg(all())] u, .. } = held; u.k();",
            "/fixture#U/k",
        ),
    ] {
        let source = format!(
            "pub struct U; pub struct Other; pub struct Held {{ pub u: Other, pub rest: u8 }}\nimpl U {{ pub fn k(&self) -> u32 {{ 1 }} }}\nimpl Other {{ pub fn k(&self) -> u32 {{ 2 }} }}\npub fn make(u: U) -> U {{ u }}\npub fn f(u: U, held: Held) {{ {body} }}\npub fn g(u: U) {{ u.k(); }}\n"
        );
        let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", &source)]);
        assert!(
            !has_edge(&index, EdgeKind::Calls, "/fixture#f", hidden),
            "{body}"
        );
        assert!(
            has_edge(&index, EdgeKind::Calls, "/fixture#g", "/fixture#U/k"),
            "{body}"
        );
    }
}

/// The targets below `fixture` that `n` of an implementation calls and reads.
fn method_targets(header: &str, member: &str, caller: &str) -> Vec<String> {
    let source = format!(
        "use std::boxed::Box as Boxed;\npub type Bytes = Vec<u8>;\npub trait R {{ {member}; {}; }}\nimpl{header} {{ {member} {{ loop {{}} }} {caller} }}\n",
        caller.split_once(" {").expect("caller body").0
    );
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", &source)]);
    let targets = |kind: EdgeKind| {
        owned_occurrences(&index)
            .into_iter()
            .filter(|edge| edge.kinds[0] == kind && occurrence_owner(edge).as_str().ends_with("/n"))
            .filter_map(|edge| {
                let (_, name) = edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .split_once("/rust/fixture#")?;
                Some(name.to_owned())
            })
            .collect::<Vec<_>>()
    };
    let calls = targets(EdgeKind::Calls);
    if caller.contains("self.") {
        assert_eq!(targets(EdgeKind::Reads), calls, "{header} {caller}");
    }
    calls
}

/// #1095: implementation header, trait method and caller of calls that run the inherent method
/// of the standard library when rustc 1.98.1 compiles them.
const STANDARD_FIRST: &[(&str, &str, &str)] = &[
    (
        "<T> R for [T]",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { self.len() }",
    ),
    (
        " R for [u8]",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { self.len() }",
    ),
    (
        " R for [u8]",
        "fn is_ascii(&self) -> bool",
        "fn n(&self) -> bool { self.is_ascii() }",
    ),
    (
        "<T> R for [T]",
        "fn len(&self) -> usize",
        "fn n(&mut self) -> usize { self.len() }",
    ),
    (
        "<T> R for [T]",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { let x = self; x.len() }",
    ),
    (
        "<T> R for [T]",
        "fn len(&self) -> usize",
        "fn n(x: &Self) -> usize { x.len() }",
    ),
    (
        "<T> R for [T]",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { Self::len(self) }",
    ),
    (
        "<T, const N: usize> R for [T; N]",
        "fn as_slice(&self) -> &[u8]",
        "fn n(&self) -> &[u8] { self.as_slice() }",
    ),
    (
        "<T> R for &[T]",
        "fn len(&self) -> usize",
        "fn n(self) -> usize { self.len() }",
    ),
    (
        "<T> R for &[T]",
        "fn len(self) -> usize",
        "fn n(self) -> usize { self.len() }",
    ),
    (
        "<T> R for &[T]",
        "fn len(self) -> usize",
        "fn n(&self) -> usize { self.len() }",
    ),
    (
        " R for &str",
        "fn len(&self) -> usize",
        "fn n(self) -> usize { self.len() }",
    ),
    (
        "<T> R for &Vec<T>",
        "fn len(&self) -> usize",
        "fn n(self) -> usize { self.len() }",
    ),
    (
        "<T> R for &std::vec::Vec<T>",
        "fn len(&self) -> usize",
        "fn n(self) -> usize { self.len() }",
    ),
    (
        " R for &String",
        "fn len(&self) -> usize",
        "fn n(self) -> usize { self.len() }",
    ),
    (
        " R for &u8",
        "fn is_ascii(self) -> bool",
        "fn n(self) -> bool { self.is_ascii() }",
    ),
    (
        "<T> R for &Option<T>",
        "fn is_some(self) -> bool",
        "fn n(self) -> bool { self.is_some() }",
    ),
    (
        "<T, E> R for &Result<T, E>",
        "fn is_ok(self) -> bool",
        "fn n(self) -> bool { self.is_ok() }",
    ),
    // A type alias of the file.
    (
        " R for &Bytes",
        "fn len(&self) -> usize",
        "fn n(self) -> usize { self.len() }",
    ),
    // Owners that are no reference, slice or array.
    (
        "<T> R for Vec<T>",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { self.len() }",
    ),
    (
        " R for str",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { self.len() }",
    ),
    (
        " R for String",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { self.len() }",
    ),
    (
        " R for i64",
        "fn abs(self) -> i64",
        "fn n(self) -> i64 { self.abs() }",
    ),
    (
        " R for char",
        "fn is_numeric(self) -> bool",
        "fn n(self) -> bool { self.is_numeric() }",
    ),
    (
        " R for bool",
        "fn then_some(self, v: u8) -> Option<u8>",
        "fn n(self) -> Option<u8> { self.then_some(1) }",
    ),
    (
        "<T> R for Option<T>",
        "fn is_some(&self) -> bool",
        "fn n(&self) -> bool { self.is_some() }",
    ),
];

#[test]
fn test_rust_inherent_methods_of_the_standard_library_come_before_trait_methods() {
    for &(header, member, caller) in STANDARD_FIRST {
        assert!(
            method_targets(header, member, caller).is_empty(),
            "{header} {member} {caller}"
        );
    }
}

#[test]
fn test_rust_calls_of_standard_inherent_methods_are_left_without_a_target() {
    // #1095: the call coverage of the file counts the site.
    for (member, complete) in [("len", false), ("beacon", true)] {
        let source = format!(
            "pub trait R {{ fn {member}(&self) -> usize; fn n(&self) -> usize; }}\nimpl<T> R for [T] {{ fn {member}(&self) -> usize {{ 0 }} fn n(&self) -> usize {{ self.{member}() }} }}\n"
        );
        let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", &source)]);
        let path = rift_core::ProjectPath::new("src/lib.rs").expect("path");
        assert_eq!(
            index.static_edge_calls_complete(&path, None),
            complete,
            "{member}"
        );
    }
}

/// #1095: the same, with the target, of calls that run the trait method.
const TRAIT_FIRST: &[(&str, &str, &str, &str)] = &[
    (
        "<T> R for [T]",
        "fn beacon(&self) -> usize",
        "fn n(&self) -> usize { self.beacon() }",
        "%5BT%5D/beacon",
    ),
    // `reverse` of a slice takes `&mut self`, which a later probe finds.
    (
        "<T> R for [T]",
        "fn reverse(&self) -> usize",
        "fn n(&self) -> usize { self.reverse() }",
        "%5BT%5D/reverse",
    ),
    // `is_ascii` is declared for slices of bytes.
    (
        "<T> R for [T]",
        "fn is_ascii(&self) -> usize",
        "fn n(&self) -> usize { self.is_ascii() }",
        "%5BT%5D/is_ascii",
    ),
    // An unstable method gives way.
    (
        "<T> R for [T]",
        "fn partition_dedup(&mut self) -> usize",
        "fn n(&mut self) -> usize { self.partition_dedup() }",
        "%5BT%5D/partition_dedup",
    ),
    // An array becomes a slice after every probe of its own type.
    (
        "<T, const N: usize> R for [T; N]",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { self.len() }",
        "%5BT;N%5D/len",
    ),
    (
        "<T, const N: usize> R for [T; N]",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { Self::len(self) }",
        "%5BT;N%5D/len",
    ),
    // The value is a reference to the owner.
    (
        "<T> R for &[T]",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { self.len() }",
        "&%5BT%5D/len",
    ),
    (
        "<T> R for &[T]",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { Self::len(self) }",
        "&%5BT%5D/len",
    ),
    (
        "<T> R for &&[T]",
        "fn len(self) -> usize",
        "fn n(self) -> usize { self.len() }",
        "&&%5BT%5D/len",
    ),
    (
        "<T> R for &mut [T]",
        "fn len(&self) -> usize",
        "fn n(self) -> usize { self.len() }",
        "&mut%20%5BT%5D/len",
    ),
    (
        " R for &str",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { self.len() }",
        "&str/len",
    ),
    (
        "<T> R for &Vec<T>",
        "fn is_sorted(self) -> usize",
        "fn n(self) -> usize { self.is_sorted() }",
        "&Vec/is_sorted",
    ),
    (
        " R for &String",
        "fn trim(self) -> usize",
        "fn n(self) -> usize { self.trim() }",
        "&String/trim",
    ),
    (
        "<T> R for &Boxed<[T]>",
        "fn len(&self) -> usize",
        "fn n(self) -> usize { self.len() }",
        "&Boxed/len",
    ),
    (
        " R for &u32",
        "fn count_ones(&self) -> u32",
        "fn n(self) -> u32 { self.count_ones() }",
        "&u32/count_ones",
    ),
    (
        " R for &char",
        "fn is_alphabetic(&self) -> bool",
        "fn n(self) -> bool { self.is_alphabetic() }",
        "&char/is_alphabetic",
    ),
    (
        "<A, B> R for (A, B)",
        "fn len(&self) -> usize",
        "fn n(&self) -> usize { self.len() }",
        "(A,B)/len",
    ),
];

#[test]
fn test_rust_trait_methods_stay_targets_where_the_probe_takes_them_first() {
    for &(header, member, caller, target) in TRAIT_FIRST {
        assert_eq!(
            method_targets(header, member, caller),
            [target],
            "{header} {member} {caller}"
        );
    }
}

#[test]
fn test_rust_reference_receivers_probe_the_type_their_method_receives() {
    // #1095: in `n(&self)` of an implementation for `&Value` the receiver is `&&Value`, so the
    // trait method of `&Value` comes before the inherent method of `Value`.
    let source = "pub trait R { fn len(&self) -> u8; fn n(&self) -> u8; fn m(self) -> u8; }\npub struct Value;\nimpl Value { pub fn len(&self) -> u8 { 0 } }\nimpl R for &Value { fn len(&self) -> u8 { 1 } fn n(&self) -> u8 { self.len() } fn m(self) -> u8 { self.len() } }\n";
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &[("src/lib.rs", source)]);
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "#&Value/n",
        "#&Value/len"
    ));
    assert!(!has_edge(
        &index,
        EdgeKind::Calls,
        "#&Value/n",
        "/fixture#Value/len"
    ));
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "#&Value/m",
        "/fixture#Value/len"
    ));
    assert!(!has_edge(
        &index,
        EdgeKind::Calls,
        "#&Value/m",
        "#&Value/len"
    ));
}

#[test]
fn test_rust_binary_calls_reach_its_own_items_and_the_package_library() {
    // Cargo links the package library into each binary under the library crate name, so
    // `use example_project::config::load_default_config` in `src/main.rs` and the written
    // path in `src/bin/tool.rs` reach the library item, and a call to an item of the binary
    // itself stays in the binary.
    let (_directory, index) = fixture_index(
        "[package]\nname='example-project'\nversion='0.1.0'\nedition='2021'\n",
        &[
            ("src/lib.rs", "pub mod config;\n"),
            (
                "src/config.rs",
                "pub fn load_default_config() -> u32 { load_config() }\nfn load_config() -> u32 { 1 }\n",
            ),
            (
                "src/main.rs",
                "use example_project::config::load_default_config;\n\nfn main() {\n    load_default_config();\n    print_root();\n}\n\nfn print_root() {}\n",
            ),
            (
                "src/bin/tool.rs",
                "fn main() { example_project::config::load_default_config(); }\n",
            ),
        ],
    );
    for (from, to) in [
        (
            "/example_project#main",
            "/example_project/config#load_default_config",
        ),
        ("/example_project#main", "/example_project#print_root"),
        ("/tool#main", "/example_project/config#load_default_config"),
        (
            "/example_project/config#load_default_config",
            "/example_project/config#load_config",
        ),
    ] {
        assert!(
            has_edge(&index, EdgeKind::Calls, from, to),
            "missing call {from} -> {to}"
        );
    }
}

/// The files that declare the targets of `from`'s calls to a symbol ending in `to`.
fn call_target_files(index: &WorkspaceIndex, from: &str, to: &str) -> Vec<String> {
    let mut files = owned_occurrences(index)
        .into_iter()
        .filter(|edge| {
            edge.kinds[0] == EdgeKind::Calls
                && occurrence_owner(edge).as_str().ends_with(from)
                && edge.target.candidate.owner.as_str().ends_with(to)
        })
        .filter_map(|edge| {
            edge.target
                .source
                .as_ref()
                .map(|source| occurrence_support::path(source).to_owned())
        })
        .collect::<Vec<_>>();
    files.sort();
    files.dedup();
    files
}

#[test]
fn test_rust_a_module_only_the_binary_declares_calls_into_the_binary() {
    // Cargo compiles `src/util.rs` in the binary alone, so `crate::helper()` there names the
    // binary's own `helper`, not the one of the library.
    let (_directory, index) = fixture_index(
        "[package]\nname='example-project'\nversion='0.1.0'\nedition='2021'\n",
        &[
            ("src/lib.rs", "pub fn helper() {}\n"),
            (
                "src/main.rs",
                "mod util;\nfn helper() {}\nfn main() { util::run(); }\n",
            ),
            ("src/util.rs", "pub fn run() { crate::helper(); }\n"),
        ],
    );
    assert_eq!(
        call_target_files(
            &index,
            "/example_project/util#run",
            "/example_project#helper"
        ),
        ["src/main.rs"]
    );
}

#[test]
fn test_rust_a_module_the_library_and_binary_declare_calls_into_each_crate() {
    // Cargo compiles `src/config.rs` once in the library and once in the binary, so
    // `crate::helper()` there names both `helper` functions, and `value.run()` the method of
    // each one's return type.
    let (_directory, index) = fixture_index(
        "[package]\nname='example-project'\nversion='0.1.0'\nedition='2021'\n",
        &[
            (
                "src/lib.rs",
                "pub mod config;\npub struct Library;\nimpl Library { pub fn run(&self) {} }\npub fn helper() -> Library { Library }\n",
            ),
            (
                "src/main.rs",
                "mod config;\nstruct Binary;\nimpl Binary { fn run(&self) {} }\nfn helper() -> Binary { Binary }\nfn main() { config::go(); }\n",
            ),
            (
                "src/config.rs",
                "pub fn go() { let value = crate::helper(); value.run(); }\n",
            ),
        ],
    );
    assert_eq!(
        call_target_files(
            &index,
            "/example_project/config#go",
            "/example_project#helper"
        ),
        ["src/lib.rs", "src/main.rs"]
    );
    for to in [
        "/example_project#Library/run",
        "/example_project#Binary/run",
    ] {
        assert!(
            has_edge(&index, EdgeKind::Calls, "/example_project/config#go", to),
            "missing call to {to}"
        );
    }
}

/// Whether the index holds a declaration whose address ends in `suffix`.
fn has_address(index: &WorkspaceIndex, suffix: &str) -> bool {
    let view = index.symbol_view().expect("symbols");
    view.normalized_graph().records().iter().any(|record| {
        record
            .identity()
            .is_some_and(|identity| identity.as_str().ends_with(suffix))
    })
}

#[test]
fn test_rust_a_module_the_library_and_binary_declare_is_addressed_in_each_crate() {
    // Cargo compiles `src/state.rs` once in the library `engine` and once in the binary
    // `app`, so its declarations have an address in each crate.
    let (_directory, index) = fixture_index(
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[lib]\nname='engine'\n",
        &[
            ("src/lib.rs", "pub mod state;\n"),
            ("src/main.rs", "mod state;\nfn main() { state::load(); }\n"),
            (
                "src/state.rs",
                "pub struct State;\npub fn load() -> State { State }\n",
            ),
        ],
    );
    for address in [
        "/engine/state#State",
        "/engine/state#load",
        "/app/state#State",
        "/app/state#load",
    ] {
        assert!(has_address(&index, address), "missing {address}");
    }
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "/app#main",
        "/app/state#load"
    ));
}

#[test]
fn test_rust_a_module_five_integration_tests_declare_is_addressed_in_each() {
    let names = ["alpha", "beta", "delta", "gamma", "omega"];
    let mut files = names
        .iter()
        .map(|name| (format!("tests/{name}.rs"), "mod common;\n".to_owned()))
        .collect::<Vec<_>>();
    files.push(("src/lib.rs".to_owned(), "pub fn run() {}\n".to_owned()));
    files.push((
        "tests/common/mod.rs".to_owned(),
        "pub fn helper() {}\n".to_owned(),
    ));
    let files = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    let (_directory, index) = fixture_index(PLAIN_MANIFEST, &files);
    for name in names {
        let address = format!("/{name}/common#helper");
        assert!(has_address(&index, &address), "missing {address}");
    }
}

#[test]
fn test_rust_a_module_one_target_declares_twice_and_another_once_keeps_every_address() {
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[
            ("src/lib.rs", "pub fn run() {}\n"),
            (
                "tests/first.rs",
                "#[path = \"support/shared.rs\"]\nmod left;\n#[path = \"support/shared.rs\"]\nmod right;\n",
            ),
            (
                "tests/second.rs",
                "#[path = \"support/shared.rs\"]\nmod only;\n",
            ),
            ("tests/support/shared.rs", "pub fn helper() {}\n"),
        ],
    );
    for address in [
        "/first/left#helper",
        "/first/right#helper",
        "/second/only#helper",
    ] {
        assert!(has_address(&index, address), "missing {address}");
    }
}

#[test]
fn test_rust_thread_local_statics_are_addressed_in_each_placement_of_their_module() {
    let (_directory, index) = fixture_index(
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[lib]\nname='engine'\n",
        &[
            (
                "src/lib.rs",
                "pub mod state;\nthread_local! { static ROOT: u8 = 0; }\n",
            ),
            ("src/main.rs", "mod state;\nfn main() {}\n"),
            (
                "src/state.rs",
                "thread_local! { static VALUE: u8 = 0; }\npub struct State;\n",
            ),
        ],
    );
    for address in ["/engine#ROOT", "/engine/state#VALUE", "/app/state#VALUE"] {
        assert!(has_address(&index, address), "missing {address}");
    }
}

/// Every call whose owner or target is declared below a `state` module, as the address
/// tails after the project.
fn state_calls(index: &WorkspaceIndex) -> std::collections::BTreeSet<(String, String)> {
    calls_owned_by(index, "/state#")
}

/// Every call whose owner address holds `owner`, as the address tails after the project.
fn calls_owned_by(
    index: &WorkspaceIndex,
    owner: &str,
) -> std::collections::BTreeSet<(String, String)> {
    let tail = |address: &rift_protocol::identity::SymbolAddress| {
        let address = address.as_str();
        let start = address
            .find("/engine")
            .or_else(|| address.find("/app"))
            .expect("crate of the address");
        address[start..].to_owned()
    };
    owned_occurrences(index)
        .into_iter()
        .filter(|edge| edge.kinds[0] == EdgeKind::Calls)
        .map(|edge| {
            (
                tail(occurrence_owner(&edge)),
                tail(&edge.target.candidate.owner),
            )
        })
        .filter(|(from, _)| from.contains(owner))
        .collect()
}

const SHARED_STATE_MANIFEST: &str =
    "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n[lib]\nname='engine'\n";

#[test]
fn test_rust_a_shared_module_calls_the_items_of_the_crate_that_owns_each_placement() {
    // Each crate compiles `src/state.rs` on its own, so `run` of the library calls the
    // library's `helper` alone, and `run` of the binary the binary's.
    let (_directory, index) = fixture_index(
        SHARED_STATE_MANIFEST,
        &[
            ("src/lib.rs", "pub mod state;\npub fn helper() {}\n"),
            (
                "src/main.rs",
                "mod state;\nfn helper() {}\nfn main() { state::run(); }\n",
            ),
            ("src/state.rs", "pub fn run() { crate::helper(); }\n"),
        ],
    );
    let expected = [
        ("/engine/state#run", "/engine#helper"),
        ("/app/state#run", "/app#helper"),
    ]
    .map(|(from, to)| (from.to_owned(), to.to_owned()));
    assert_eq!(state_calls(&index), expected.into_iter().collect());
}

#[test]
fn test_rust_a_shared_module_calls_the_methods_of_its_own_placement() {
    // `value.run()` names `State::run` of the crate that compiles the placement.
    let (_directory, index) = fixture_index(
        SHARED_STATE_MANIFEST,
        &[
            ("src/lib.rs", "pub mod state;\n"),
            ("src/main.rs", "mod state;\nfn main() {}\n"),
            (
                "src/state.rs",
                "pub struct State;\nimpl State { pub fn run(&self) {} }\npub fn invoke(value: &State) { value.run(); }\n",
            ),
        ],
    );
    let expected = [
        ("/engine/state#invoke", "/engine/state#State/run"),
        ("/app/state#invoke", "/app/state#State/run"),
    ]
    .map(|(from, to)| (from.to_owned(), to.to_owned()));
    assert_eq!(state_calls(&index), expected.into_iter().collect());
}

#[test]
fn test_rust_a_shared_module_method_calls_the_items_of_its_own_crate() {
    let (_directory, index) = fixture_index(
        SHARED_STATE_MANIFEST,
        &[
            ("src/lib.rs", "pub mod state;\npub fn helper() {}\n"),
            ("src/main.rs", "mod state;\nfn helper() {}\nfn main() {}\n"),
            (
                "src/state.rs",
                "pub struct State;\nimpl State { pub fn run(&self) { crate::helper(); } }\n",
            ),
        ],
    );
    let expected = [
        ("/engine/state#State/run", "/engine#helper"),
        ("/app/state#State/run", "/app#helper"),
    ]
    .map(|(from, to)| (from.to_owned(), to.to_owned()));
    assert_eq!(state_calls(&index), expected.into_iter().collect());
}

#[test]
fn test_rust_a_shared_module_factory_result_calls_the_method_of_its_own_placement() {
    // `make()` returns the `State` of the crate that compiles the placement, so
    // `value.run()` names that crate's `State::run`.
    let (_directory, index) = fixture_index(
        SHARED_STATE_MANIFEST,
        &[
            ("src/lib.rs", "pub mod state;\n"),
            ("src/main.rs", "mod state;\nfn main() {}\n"),
            (
                "src/state.rs",
                "pub struct State;\nimpl State { pub fn run(&self) {} }\npub fn make() -> State { State }\npub fn invoke() { let value = make(); value.run(); }\n",
            ),
        ],
    );
    let expected = [
        ("/engine/state#invoke", "/engine/state#make"),
        ("/engine/state#invoke", "/engine/state#State/run"),
        ("/app/state#invoke", "/app/state#make"),
        ("/app/state#invoke", "/app/state#State/run"),
    ]
    .map(|(from, to)| (from.to_owned(), to.to_owned()));
    assert_eq!(state_calls(&index), expected.into_iter().collect());
}

#[test]
fn test_rust_a_factory_result_calls_the_method_of_each_crate_that_shares_the_package_name() {
    // The library and the binary are both the crate `app`, and each compiles
    // `src/state.rs`. `crate::State` names `Library` in one and `Binary` in the other, so
    // `value.run()` names the `run` of both.
    let (_directory, index) = fixture_index(
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
        &[
            (
                "src/lib.rs",
                "pub mod state;\npub struct Library;\nimpl Library { pub fn run(&self) {} }\npub use Library as State;\n",
            ),
            (
                "src/main.rs",
                "mod state;\npub struct Binary;\nimpl Binary { pub fn run(&self) {} }\npub use Binary as State;\nfn main() {}\n",
            ),
            (
                "src/state.rs",
                "pub fn make() -> crate::State { crate::State }\npub fn invoke() { let value = make(); value.run(); }\n",
            ),
        ],
    );
    let expected = [
        ("/app/state#invoke", "/app/state#make"),
        ("/app/state#invoke", "/app#Library/run"),
        ("/app/state#invoke", "/app#Binary/run"),
    ]
    .map(|(from, to)| (from.to_owned(), to.to_owned()));
    assert_eq!(state_calls(&index), expected.into_iter().collect());
}

const SHARED_NAME_LIBRARY: &str =
    "pub struct Library;\nimpl Library { pub fn run(&self) {} }\npub use Library as State;\n";
const SHARED_NAME_BINARY: &str =
    "pub struct Binary;\nimpl Binary { pub fn run(&self) {} }\npub use Binary as State;\n";

#[test]
fn test_rust_a_binary_root_reads_a_factory_result_in_the_binary() {
    // The binary compiles `src/state.rs` in its own module tree, where `crate::State`
    // names `Binary`, so `value.run()` in the binary root names `Binary::run`.
    let (_directory, index) = fixture_index(
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
        &[
            (
                "src/lib.rs",
                &format!("pub mod state;\n{SHARED_NAME_LIBRARY}"),
            ),
            (
                "src/main.rs",
                &format!(
                    "mod state;\n{SHARED_NAME_BINARY}fn main() {{ let value = state::make(); value.run(); }}\n"
                ),
            ),
            (
                "src/state.rs",
                "pub fn make() -> crate::State { crate::State }\n",
            ),
        ],
    );
    let expected = [
        ("/app#main", "/app/state#make"),
        ("/app#main", "/app#Binary/run"),
    ]
    .map(|(from, to)| (from.to_owned(), to.to_owned()));
    assert_eq!(
        calls_owned_by(&index, "#main"),
        expected.into_iter().collect()
    );
}

#[test]
fn test_rust_a_factory_named_through_the_library_returns_the_library_type() {
    // `app::state::make` names the factory of the library in the library, through
    // `extern crate self as app`, and in the binary, through its dependency on the
    // library. `crate::State` names `Library` there, so both name `Library::run`.
    let (_directory, index) = fixture_index(
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
        &[
            (
                "src/lib.rs",
                &format!(
                    "extern crate self as app;\npub mod state;\npub mod shared;\n{SHARED_NAME_LIBRARY}"
                ),
            ),
            (
                "src/main.rs",
                &format!("mod state;\nmod shared;\n{SHARED_NAME_BINARY}fn main() {{}}\n"),
            ),
            (
                "src/state.rs",
                "pub fn make() -> crate::State { crate::State }\n",
            ),
            (
                "src/shared.rs",
                "pub fn invoke() { let value = app::state::make(); value.run(); }\n",
            ),
        ],
    );
    let expected = [
        ("/app/shared#invoke", "/app/state#make"),
        ("/app/shared#invoke", "/app#Library/run"),
    ]
    .map(|(from, to)| (from.to_owned(), to.to_owned()));
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        expected.into_iter().collect()
    );
}

/// A package whose binary module tree returns to a file it already holds: rustc refuses
/// the binary alone as circular modules, and the library keeps the address `library`.
fn assert_circular_binary_leaves_the_library(files: &[(&str, &str)], library: &str) {
    let (_directory, index) = fixture_index("[package]\nname='app'\nversion='0.1.0'\n", files);
    assert!(has_address(&index, library), "missing {library}");
}

#[test]
fn test_rust_a_binary_root_that_declares_itself_leaves_the_library_its_addresses() {
    // The library holds `src/main.rs` at `app::main`; the binary root declares
    // `mod main;` as well, which names the root itself: circular modules.
    assert_circular_binary_leaves_the_library(
        &[
            ("src/lib.rs", "mod main;\npub fn kept() {}\n"),
            ("src/main.rs", "pub struct Root;\nmod main;\nfn main() {}\n"),
            ("src/main/main.rs", "pub struct Leaf;\n"),
        ],
        "/app#kept",
    );
}

#[test]
fn test_rust_a_binary_root_a_shared_module_declares_leaves_the_library_its_addresses() {
    // `src/c.rs` is a module of the library and of the binary, and declares the binary
    // root again through `#[path]`: circular modules below a file both crates hold.
    assert_circular_binary_leaves_the_library(
        &[
            ("src/lib.rs", "mod c;\npub fn kept() {}\n"),
            ("src/main.rs", "pub struct Root;\nmod c;\nfn main() {}\n"),
            ("src/c.rs", "#[path = \"main.rs\"]\nmod b;\n"),
            ("src/main/c.rs", "pub struct Leaf;\n"),
        ],
        "/app#kept",
    );
}

const ROOT_LIBRARY: &str =
    "pub struct Library;\nimpl Library { pub fn run(&self) {} }\npub use Library as Root;\n";
const ROOT_BINARY: &str =
    "pub struct Binary;\nimpl Binary { pub fn run(&self) {} }\npub use Binary as Root;\n";

/// The index of a package whose library and binary both declare `src/state.rs` and
/// `src/shared.rs`, with `Root` naming `Library` in one and `Binary` in the other.
fn shared_root_index(
    library: &str,
    binary: &str,
    state: &str,
    shared: &str,
) -> (tempfile::TempDir, WorkspaceIndex) {
    fixture_index(
        "[package]\nname='app'\nversion='0.1.0'\nedition='2021'\n",
        &[
            (
                "src/lib.rs",
                &format!(
                    "extern crate self as app;\npub mod state;\npub mod shared;\n{ROOT_LIBRARY}{library}"
                ),
            ),
            (
                "src/main.rs",
                &format!("mod state;\nmod shared;\n{ROOT_BINARY}{binary}"),
            ),
            ("src/state.rs", state),
            ("src/shared.rs", shared),
        ],
    )
}

fn owned_calls(pairs: &[(&str, &str)]) -> std::collections::BTreeSet<(String, String)> {
    pairs
        .iter()
        .map(|(from, to)| ((*from).to_owned(), (*to).to_owned()))
        .collect()
}

const FIELD_FACTORY_STATE: &str = "pub struct Holder { pub factory: fn() -> crate::Root }\nfn root() -> crate::Root { crate::Root }\npub fn make() -> Holder { Holder { factory: root } }\n";

#[test]
fn test_rust_a_function_field_of_a_library_value_returns_the_library_type() {
    // `app::state::make` makes the `Holder` of the library in both crates, and its
    // `factory` field is declared there, where `crate::Root` names `Library`.
    let (_directory, index) = shared_root_index(
        "",
        "fn main() {}\n",
        FIELD_FACTORY_STATE,
        "pub fn invoke() { let value = app::state::make(); let result = (value.factory)(); result.run(); }\n",
    );
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        owned_calls(&[
            ("/app/shared#invoke", "/app/state#make"),
            ("/app/shared#invoke", "/app#Library/run"),
        ])
    );
}

#[test]
fn test_rust_a_method_factory_of_a_library_value_returns_the_library_type() {
    // `value` is the `Holder` of the library in both crates, so `value.root()` returns
    // the `Root` of the library.
    let (_directory, index) = shared_root_index(
        "",
        "fn main() {}\n",
        "pub struct Holder;\nimpl Holder { pub fn root(&self) -> crate::Root { crate::Root } }\npub fn make() -> Holder { Holder }\n",
        "pub fn invoke() { let value = app::state::make(); let result = value.root(); result.run(); }\n",
    );
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        owned_calls(&[
            ("/app/shared#invoke", "/app/state#make"),
            ("/app/shared#invoke", "/app/state#Holder/root"),
            ("/app/shared#invoke", "/app#Library/run"),
        ])
    );
}

#[test]
fn test_rust_a_factory_the_binary_imports_from_the_library_returns_the_library_type() {
    // `crate::build` names the factory of the library in both crates: the binary
    // root imports it through the library's crate name.
    let (_directory, index) = shared_root_index(
        "pub use state::make as build;\n",
        "pub use app::state::make as build;\nfn main() {}\n",
        "pub fn make() -> crate::Root { crate::Root }\n",
        "pub fn invoke() { let value = crate::build(); value.run(); }\n",
    );
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        owned_calls(&[
            ("/app/shared#invoke", "/app/state#make"),
            ("/app/shared#invoke", "/app#Library/run"),
        ])
    );
}

#[test]
fn test_rust_a_binary_root_reads_a_function_field_in_the_crate_of_its_value() {
    // The binary root makes one `Holder` in its own module tree and one in the
    // library; the `factory` field of each returns the `Root` of its crate.
    let (_directory, index) = shared_root_index(
        "",
        "fn main() { let own = state::make(); let made = (own.factory)(); made.run(); let other = app::state::make(); let result = (other.factory)(); result.run(); }\n",
        FIELD_FACTORY_STATE,
        "pub fn idle() {}\n",
    );
    assert_eq!(
        calls_owned_by(&index, "#main"),
        owned_calls(&[
            ("/app#main", "/app/state#make"),
            ("/app#main", "/app#Binary/run"),
            ("/app#main", "/app#Library/run"),
        ])
    );
}

const LIBRARY_HOLDER_STATE: &str =
    "pub struct Holder;\nimpl Holder { pub fn root(&self) -> crate::Root { crate::Root } }\n";

#[test]
fn test_rust_a_factory_a_glob_imports_from_the_library_returns_the_library_type() {
    // `use crate::*` brings `build` into the shared module in both crates, and `build`
    // names the factory of the library in both: the binary root imports it from there.
    let (_directory, index) = shared_root_index(
        "pub use state::make as build;\n",
        "pub use app::state::make as build;\nfn main() {}\n",
        "pub fn make() -> crate::Root { crate::Root }\n",
        "use crate::*;\npub fn invoke() { let value = build(); value.run(); }\n",
    );
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        owned_calls(&[
            ("/app/shared#invoke", "/app/state#make"),
            ("/app/shared#invoke", "/app#Library/run"),
        ])
    );
}

#[test]
fn test_rust_a_returned_library_value_keeps_the_crate_of_its_declared_type() {
    // `crate::LibHolder` names the `Holder` of the library in both crates, so the
    // value `wrap` returns has the `root` method that returns the library's `Root`.
    let (_directory, index) = shared_root_index(
        "pub use state::Holder as LibHolder;\n",
        "pub use app::state::Holder as LibHolder;\nfn main() {}\n",
        LIBRARY_HOLDER_STATE,
        "pub fn wrap() -> crate::LibHolder { todo!() }\npub fn invoke() { let value = wrap(); let result = value.root(); result.run(); }\n",
    );
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        owned_calls(&[
            ("/app/shared#invoke", "/app/shared#wrap"),
            ("/app/shared#invoke", "/app/state#Holder/root"),
            ("/app/shared#invoke", "/app#Library/run"),
        ])
    );
}

#[test]
fn test_rust_a_typed_library_receiver_keeps_the_crate_of_its_type() {
    // The parameter type names the `Holder` of the library in both crates, so
    // `value.root()` returns the library's `Root`.
    let (_directory, index) = shared_root_index(
        "pub use state::Holder as LibHolder;\n",
        "pub use app::state::Holder as LibHolder;\nfn main() {}\n",
        LIBRARY_HOLDER_STATE,
        "pub fn invoke(value: &crate::LibHolder) { let result = value.root(); result.run(); }\n",
    );
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        owned_calls(&[
            ("/app/shared#invoke", "/app/state#Holder/root"),
            ("/app/shared#invoke", "/app#Library/run"),
        ])
    );
}

#[test]
fn test_rust_a_typed_receiver_a_glob_imports_keeps_the_crate_of_its_type() {
    // `use crate::*` brings `LibHolder` into the shared module in both crates, and it
    // names the `Holder` of the library in both.
    let (_directory, index) = shared_root_index(
        "pub use state::Holder as LibHolder;\n",
        "pub use app::state::Holder as LibHolder;\nfn main() {}\n",
        LIBRARY_HOLDER_STATE,
        "use crate::*;\npub fn invoke(value: &LibHolder) { let result = value.root(); result.run(); }\n",
    );
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        owned_calls(&[
            ("/app/shared#invoke", "/app/state#Holder/root"),
            ("/app/shared#invoke", "/app#Library/run"),
        ])
    );
}

#[test]
fn test_rust_a_returned_value_a_glob_imports_keeps_the_crate_of_its_declared_type() {
    // The return type `LibHolder` comes from `use crate::*` and names the `Holder` of
    // the library in both crates.
    let (_directory, index) = shared_root_index(
        "pub use state::Holder as LibHolder;\n",
        "pub use app::state::Holder as LibHolder;\nfn main() {}\n",
        LIBRARY_HOLDER_STATE,
        "use crate::*;\npub fn wrap() -> LibHolder { todo!() }\npub fn invoke() { let value = wrap(); let result = value.root(); result.run(); }\n",
    );
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        owned_calls(&[
            ("/app/shared#invoke", "/app/shared#wrap"),
            ("/app/shared#invoke", "/app/state#Holder/root"),
            ("/app/shared#invoke", "/app#Library/run"),
        ])
    );
}

const NESTED_HOLDER_LIBRARY: &str = "pub use state::Holder as LibHolder;\n";
const NESTED_HOLDER_BINARY: &str = "pub use app::state::Holder as LibHolder;\nfn main() {}\n";
const NESTED_HOLDER_STATE: &str = "pub struct Holder { pub factory: fn() -> crate::Root }\nimpl Holder { pub fn root(&self) -> crate::Root { crate::Root } }\npub struct Outer { pub holder: crate::LibHolder }\npub fn make() -> Outer { todo!() }\n";

#[test]
fn test_rust_a_function_field_of_a_nested_library_value_returns_the_library_type() {
    // `Outer` belongs to each crate, and its `holder` field names the `Holder` of the
    // library in both, whose `factory` field returns the library's `Root`.
    let (_directory, index) = shared_root_index(
        NESTED_HOLDER_LIBRARY,
        NESTED_HOLDER_BINARY,
        NESTED_HOLDER_STATE,
        "pub fn invoke() { let value = crate::state::make(); let result = (value.holder.factory)(); result.run(); }\n",
    );
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        owned_calls(&[
            ("/app/shared#invoke", "/app/state#make"),
            ("/app/shared#invoke", "/app#Library/run"),
        ])
    );
}

#[test]
fn test_rust_a_method_factory_of_a_nested_library_value_returns_the_library_type() {
    // `value.holder` is the `Holder` of the library in both crates, so its `root`
    // method returns the library's `Root`.
    let (_directory, index) = shared_root_index(
        NESTED_HOLDER_LIBRARY,
        NESTED_HOLDER_BINARY,
        NESTED_HOLDER_STATE,
        "pub fn invoke() { let value = crate::state::make(); let result = value.holder.root(); result.run(); }\n",
    );
    assert_eq!(
        calls_owned_by(&index, "/shared#"),
        owned_calls(&[
            ("/app/shared#invoke", "/app/state#make"),
            ("/app/shared#invoke", "/app/state#Holder/root"),
            ("/app/shared#invoke", "/app#Library/run"),
        ])
    );
}

/// A member manifest of edition 2021 with the given dependency tables.
fn member_manifest(name: &str, tables: &str) -> String {
    format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n{tables}")
}

#[test]
fn test_rust_a_test_named_after_another_library_keeps_the_calls_of_that_library() {
    // The integration test `two` of package `one` and the library of package `two` are
    // separate crates that share a name.
    let one = member_manifest("one", "[dependencies]\ntwo={path='../two'}\n");
    let two = member_manifest("two", "");
    let (_directory, index) = fixture_index(
        "[workspace]\nmembers=['one','two']\n",
        &[
            ("one/Cargo.toml", one.as_str()),
            ("one/src/lib.rs", "pub fn run() { two::api(); }\n"),
            (
                "one/tests/two.rs",
                "#[test]\nfn t() { two::api(); one::run(); }\n",
            ),
            ("two/Cargo.toml", two.as_str()),
            (
                "two/src/lib.rs",
                "pub fn api() { inner(); }\nfn inner() {}\n",
            ),
        ],
    );
    for (from, to) in [
        ("/two#api", "/two#inner"),
        ("/one#run", "/two#api"),
        ("/two#t", "/two#api"),
        ("/two#t", "/one#run"),
    ] {
        assert!(
            has_edge(&index, EdgeKind::Calls, from, to),
            "missing call {from} -> {to}"
        );
    }
}

#[test]
fn test_rust_tests_of_one_name_in_two_packages_keep_their_calls() {
    let root =
        "mod cases;\nfn setup() {}\n#[test]\nfn t() { setup(); cases::case(); NAME::api(); }\n";
    let sources = ["one", "two"].map(|name| {
        (
            member_manifest(name, ""),
            root.replace("NAME", name),
            format!("pub fn case() {{ {name}::api(); }}\n"),
        )
    });
    let mut files = Vec::new();
    for (name, (manifest, root, cases)) in ["one", "two"].into_iter().zip(&sources) {
        files.push((format!("{name}/Cargo.toml"), manifest.as_str()));
        files.push((format!("{name}/src/lib.rs"), "pub fn api() {}\n"));
        files.push((format!("{name}/tests/it/main.rs"), root.as_str()));
        files.push((format!("{name}/tests/it/cases.rs"), cases.as_str()));
    }
    let files = files
        .iter()
        .map(|(path, source)| (path.as_str(), *source))
        .collect::<Vec<_>>();
    let (_directory, index) = fixture_index("[workspace]\nmembers=['one','two']\n", &files);
    for name in ["one", "two"] {
        let root = format!("{name}/tests/it/main.rs");
        let cases = format!("{name}/tests/it/cases.rs");
        let library = format!("{name}/src/lib.rs");
        for (from, to, file) in [
            ("/it#t", "/it#setup", &root),
            ("/it#t", "/it/cases#case", &cases),
            ("/it#t", "#api", &library),
            ("/it/cases#case", "#api", &library),
        ] {
            assert!(
                call_target_files(&index, from, to).contains(file),
                "missing call {from} -> {to} in {file}"
            );
        }
    }
}

#[test]
fn test_rust_a_module_five_files_of_a_test_include_keeps_every_address() {
    let includer = "#[path = \"util/mod.rs\"]\nmod util;\n#[test]\nfn t() { util::top(); }\n";
    let names = ["a", "b", "c", "d", "e"];
    let paths = names.map(|name| format!("tests/suite/{name}.rs"));
    let mut files = vec![
        ("src/lib.rs", "pub fn root() { leaf(); }\nfn leaf() {}\n"),
        (
            "tests/suite/main.rs",
            "mod a;\nmod b;\nmod c;\nmod d;\nmod e;\n",
        ),
        (
            "tests/suite/util/mod.rs",
            "pub mod inner;\npub fn top() { inner::leaf(); }\n",
        ),
        ("tests/suite/util/inner.rs", "pub fn leaf() {}\n"),
    ];
    files.extend(paths.iter().map(|path| (path.as_str(), includer)));
    let (_directory, index) = fixture_index(
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        &files,
    );
    assert!(has_address(&index, "/fixture#root"));
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#root",
        "/fixture#leaf"
    ));
    for name in names {
        for address in [
            format!("/suite/{name}#t"),
            format!("/suite/{name}/util#top"),
            format!("/suite/{name}/util/inner#leaf"),
        ] {
            assert!(has_address(&index, &address), "missing {address}");
        }
    }
}

#[test]
fn test_rust_a_circular_example_leaves_the_library_its_addresses_and_calls() {
    // rustc refuses the example alone as circular modules; the library still builds.
    let (_directory, index) = fixture_index(
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        &[
            ("src/lib.rs", "pub fn root() { leaf(); }\nfn leaf() {}\n"),
            (
                "examples/demo.rs",
                "#[path = \"demo.rs\"]\nmod again;\nfn main() {}\n",
            ),
            ("tests/sound.rs", "#[test]\nfn t() { fixture::root(); }\n"),
        ],
    );
    for address in ["/fixture#root", "/fixture#leaf", "/sound#t"] {
        assert!(has_address(&index, address), "missing {address}");
    }
    for (from, to) in [
        ("/fixture#root", "/fixture#leaf"),
        ("/sound#t", "/fixture#root"),
    ] {
        assert!(
            has_edge(&index, EdgeKind::Calls, from, to),
            "missing call {from} -> {to}"
        );
    }
}

#[test]
fn test_rust_tests_call_into_the_dev_dependencies_of_their_package() {
    let two = member_manifest("two", "[dev-dependencies]\nthree={path='../three'}\n");
    let three = member_manifest("three", "");
    let (_directory, index) = fixture_index(
        "[workspace]\nmembers=['two','three']\n",
        &[
            ("two/Cargo.toml", two.as_str()),
            ("two/src/lib.rs", "pub fn api() {}\n"),
            (
                "two/tests/solo.rs",
                "#[test]\nfn t() { two::api(); three::dev(); }\n",
            ),
            ("three/Cargo.toml", three.as_str()),
            ("three/src/lib.rs", "pub fn dev() {}\n"),
        ],
    );
    for to in ["/two#api", "/three#dev"] {
        assert!(
            has_edge(&index, EdgeKind::Calls, "/solo#t", to),
            "missing call to {to}"
        );
    }
}

#[test]
fn test_rust_an_edition_2015_binary_calls_the_library_its_root_declares() {
    let (_directory, index) = fixture_index(
        "[package]\nname='old'\nversion='0.1.0'\n",
        &[
            ("src/lib.rs", "pub fn run() {}\n"),
            (
                "src/main.rs",
                "extern crate old;\nfn main() { old::run(); helper(); }\nfn helper() {}\n",
            ),
        ],
    );
    for to in ["/old#run", "/old#helper"] {
        assert!(
            has_edge(&index, EdgeKind::Calls, "/old#main", to),
            "missing call to {to}"
        );
    }
}

#[test]
fn test_rust_a_test_named_after_a_library_keeps_the_calls_below_its_inline_modules() {
    // Both crates named `two` declare `suite::cases` in an inline module; each reads the
    // file from its own folder.
    let one = member_manifest("one", "[dependencies]\ntwo={path='../two'}\n");
    let two = member_manifest("two", "");
    let (_directory, index) = fixture_index(
        "[workspace]\nmembers=['one','two']\n",
        &[
            ("one/Cargo.toml", one.as_str()),
            ("one/src/lib.rs", "pub fn run() { two::api(); }\n"),
            (
                "one/tests/two.rs",
                "mod suite { pub mod cases; }\n#[test]\nfn t() { suite::cases::case(); }\n",
            ),
            (
                "one/tests/suite/cases.rs",
                "pub fn case() { two::api(); }\n",
            ),
            ("two/Cargo.toml", two.as_str()),
            (
                "two/src/lib.rs",
                "mod suite { pub mod cases; }\npub fn api() { suite::cases::case(); }\n",
            ),
            (
                "two/src/suite/cases.rs",
                "pub fn case() { inner(); }\nfn inner() {}\n",
            ),
        ],
    );
    for (from, to, file) in [
        (
            "/two#api",
            "/two/suite/cases#case",
            "two/src/suite/cases.rs",
        ),
        (
            "/two/suite/cases#case",
            "/two/suite/cases#inner",
            "two/src/suite/cases.rs",
        ),
        ("/one#run", "/two#api", "two/src/lib.rs"),
        (
            "/two#t",
            "/two/suite/cases#case",
            "one/tests/suite/cases.rs",
        ),
        ("/two/suite/cases#case", "/two#api", "two/src/lib.rs"),
    ] {
        assert!(
            call_target_files(&index, from, to).contains(&file.to_owned()),
            "missing call {from} -> {to} in {file}"
        );
    }
}

#[test]
fn test_rust_tests_of_one_name_in_two_packages_keep_the_calls_below_their_inline_modules() {
    let root = "mod suite { pub mod cases; }\nfn setup() {}\n#[test]\n\
                fn t() { setup(); suite::cases::case(); NAME::api(); }\n";
    let sources = ["one", "two"].map(|name| {
        (
            member_manifest(name, ""),
            root.replace("NAME", name),
            format!("pub fn case() {{ {name}::api(); }}\n"),
        )
    });
    let mut files = Vec::new();
    for (name, (manifest, root, cases)) in ["one", "two"].into_iter().zip(&sources) {
        files.push((format!("{name}/Cargo.toml"), manifest.as_str()));
        files.push((format!("{name}/src/lib.rs"), "pub fn api() {}\n"));
        files.push((format!("{name}/tests/it.rs"), root.as_str()));
        files.push((format!("{name}/tests/suite/cases.rs"), cases.as_str()));
    }
    let files = files
        .iter()
        .map(|(path, source)| (path.as_str(), *source))
        .collect::<Vec<_>>();
    let (_directory, index) = fixture_index("[workspace]\nmembers=['one','two']\n", &files);
    for name in ["one", "two"] {
        let root = format!("{name}/tests/it.rs");
        let cases = format!("{name}/tests/suite/cases.rs");
        let library = format!("{name}/src/lib.rs");
        for (from, to, file) in [
            ("/it#t", "/it#setup", &root),
            ("/it#t", "/it/suite/cases#case", &cases),
            ("/it#t", "#api", &library),
            ("/it/suite/cases#case", "#api", &library),
        ] {
            assert!(
                call_target_files(&index, from, to).contains(file),
                "missing call {from} -> {to} in {file}"
            );
        }
    }
}

#[test]
fn test_rust_four_levels_of_five_includes_keep_every_address_and_call() {
    // Each level declares the next file five times, so the leaf has 625 module paths.
    let include = |file: &str| {
        (0..5)
            .map(|index| format!("#[path = \"{file}\"]\npub mod m{index};\n"))
            .collect::<Vec<_>>()
            .concat()
    };
    let root = format!(
        "{}pub fn root() {{ leaf(); }}\nfn leaf() {{}}\n",
        include("a.rs")
    );
    let (first, second, third) = (include("b.rs"), include("c.rs"), include("d.rs"));
    let (_directory, index) = fixture_index(
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        &[
            ("src/lib.rs", root.as_str()),
            ("src/a.rs", first.as_str()),
            ("src/b.rs", second.as_str()),
            ("src/c.rs", third.as_str()),
            ("src/d.rs", "pub fn end() { inner(); }\nfn inner() {}\n"),
        ],
    );
    for address in [
        "/fixture#root",
        "/fixture/m0/m0/m0/m0#end",
        "/fixture/m4/m4/m4/m4#end",
        "/fixture/m2/m3/m1/m4#inner",
    ] {
        assert!(has_address(&index, address), "missing {address}");
    }
    for (from, to) in [
        ("/fixture#root", "/fixture#leaf"),
        ("/fixture/m0/m0/m0/m0#end", "/fixture/m0/m0/m0/m0#inner"),
        ("/fixture/m4/m4/m4/m4#end", "/fixture/m4/m4/m4/m4#inner"),
    ] {
        assert!(
            has_edge(&index, EdgeKind::Calls, from, to),
            "missing call {from} -> {to}"
        );
    }
}

#[test]
fn test_rust_a_file_one_root_includes_257_times_keeps_every_address() {
    let mut root = (0..257)
        .map(|index| format!("#[path = \"shared.rs\"]\npub mod m{index};\n"))
        .collect::<Vec<_>>()
        .concat();
    root.push_str("pub fn root() { leaf(); }\nfn leaf() {}\n");
    let (_directory, index) = fixture_index(
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        &[
            ("src/lib.rs", root.as_str()),
            ("src/shared.rs", "pub fn end() {}\n"),
        ],
    );
    for address in ["/fixture#root", "/fixture/m0#end", "/fixture/m256#end"] {
        assert!(has_address(&index, address), "missing {address}");
    }
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#root",
        "/fixture#leaf"
    ));
}

#[test]
fn test_rust_three_levels_of_five_includes_keep_every_address_and_call() {
    // Each level declares the next file five times, so the leaf has 125 module paths.
    let include = |file: &str| {
        (0..5)
            .map(|index| format!("#[path = \"{file}\"]\npub mod m{index};\n"))
            .collect::<Vec<_>>()
            .concat()
    };
    let root = format!(
        "{}pub fn root() {{ leaf(); }}\nfn leaf() {{}}\n",
        include("a.rs")
    );
    let first = include("b.rs");
    let second = include("c.rs");
    let (_directory, index) = fixture_index(
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        &[
            ("src/lib.rs", root.as_str()),
            ("src/a.rs", first.as_str()),
            ("src/b.rs", second.as_str()),
            ("src/c.rs", "pub fn end() { inner(); }\nfn inner() {}\n"),
        ],
    );
    for address in [
        "/fixture#root",
        "/fixture/m0/m0/m0#end",
        "/fixture/m4/m4/m4#end",
        "/fixture/m2/m3/m1#inner",
    ] {
        assert!(has_address(&index, address), "missing {address}");
    }
    for (from, to) in [
        ("/fixture#root", "/fixture#leaf"),
        ("/fixture/m0/m0/m0#end", "/fixture/m0/m0/m0#inner"),
        ("/fixture/m4/m4/m4#end", "/fixture/m4/m4/m4#inner"),
    ] {
        assert!(
            has_edge(&index, EdgeKind::Calls, from, to),
            "missing call {from} -> {to}"
        );
    }
}

#[test]
fn test_rust_six_levels_of_five_includes_keep_the_library_addresses() {
    // Each level declares the next file five times, so the library holds 19530 module
    // paths beside its root. cargo builds it, and the walk keeps it within its budget.
    let include = |file: &str| {
        (0..5)
            .map(|index| format!("#[path = \"{file}\"]\npub mod m{index};\n"))
            .collect::<Vec<_>>()
            .concat()
    };
    let root = format!(
        "{}pub fn root() {{ leaf(); }}\nfn leaf() {{}}\n",
        include("a.rs")
    );
    let levels = ["b.rs", "c.rs", "d.rs", "e.rs", "f.rs"].map(include);
    let (_directory, index) = fixture_index(
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        &[
            ("src/lib.rs", root.as_str()),
            ("src/a.rs", levels[0].as_str()),
            ("src/b.rs", levels[1].as_str()),
            ("src/c.rs", levels[2].as_str()),
            ("src/d.rs", levels[3].as_str()),
            ("src/e.rs", levels[4].as_str()),
            ("src/f.rs", "pub fn end() {}\n"),
        ],
    );
    for address in [
        "/fixture#root",
        "/fixture/m0/m0/m0/m0/m0/m0#end",
        "/fixture/m4/m4/m4/m4/m4/m4#end",
        "/fixture/m2/m3/m1/m4/m0/m2#end",
    ] {
        assert!(has_address(&index, address), "missing {address}");
    }
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#root",
        "/fixture#leaf"
    ));
}

#[test]
fn test_rust_an_example_that_repeats_includes_past_its_budget_leaves_the_other_crates() {
    // The example includes one file 200 times, and that file includes 260 others once:
    // no file has more than 200 module paths, and the example 52200. It alone leaves the
    // index; the library and the other example keep their addresses.
    let repeated = (0..200)
        .map(|index| format!("#[path = \"wide/hub.rs\"]\nmod m{index};\n"))
        .collect::<Vec<_>>()
        .concat();
    let hub = (0..260)
        .map(|index| format!("#[path = \"n{index}.rs\"]\npub mod n{index};\n"))
        .collect::<Vec<_>>()
        .concat();
    let mut files = vec![
        (
            "src/lib.rs".to_owned(),
            "pub fn root() { leaf(); }\nfn leaf() {}\n".to_owned(),
        ),
        ("examples/sound.rs".to_owned(), "fn main() {}\n".to_owned()),
        (
            "examples/wide.rs".to_owned(),
            format!("{repeated}fn main() {{}}\n"),
        ),
        ("examples/wide/hub.rs".to_owned(), hub),
    ];
    files.extend((0..260).map(|index| {
        (
            format!("examples/wide/n{index}.rs"),
            "pub fn end() {}\n".to_owned(),
        )
    }));
    let selected = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect::<Vec<_>>();
    let (_directory, index) = fixture_index(
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\n",
        &selected,
    );
    for address in ["/fixture#root", "/fixture#leaf", "/sound#main"] {
        assert!(has_address(&index, address), "missing {address}");
    }
    assert!(!has_address(&index, "/wide#main"));
    assert!(has_edge(
        &index,
        EdgeKind::Calls,
        "/fixture#root",
        "/fixture#leaf"
    ));
}

#[test]
fn test_rust_examples_refused_on_successive_walks_leave_a_sound_example_its_addresses() {
    // `first` and `third` declare themselves through the `mod` item a transparent macro
    // passes on, and both include `ex/t.rs`: the first walk refuses both. Without them
    // the walk of `second` follows `ex/t.rs` back to its own root, and the second walk
    // refuses it. `cargo check --example sound` succeeds, and `sound` keeps its address.
    let keep = "macro_rules! keep { ($($item:item)*) => { $( #[cfg(all())] $item )* } }\n";
    let (first, second, third) = (
        format!("{keep}keep! {{ mod a; }}\n#[path = \"t.rs\"]\nmod t;\nfn main() {{}}\n"),
        format!("{keep}keep! {{ mod mid; }}\nfn main() {{}}\n"),
        format!("{keep}keep! {{ mod c; }}\n#[path = \"t.rs\"]\nmod t;\nfn main() {{}}\n"),
    );
    let (_directory, index) = fixture_index(
        "[package]\nname='fixture'\nversion='0.1.0'\nedition='2021'\nautoexamples=false\n\
         [[example]]\nname='first'\npath='ex/a.rs'\n\
         [[example]]\nname='second'\npath='ex/b.rs'\n\
         [[example]]\nname='third'\npath='ex/c.rs'\n\
         [[example]]\nname='sound'\npath='ex/sound.rs'\n",
        &[
            ("src/lib.rs", "pub fn root() {}\n"),
            ("ex/a.rs", first.as_str()),
            ("ex/b.rs", second.as_str()),
            ("ex/c.rs", third.as_str()),
            ("ex/mid.rs", "#[path = \"t.rs\"]\npub mod u;\n"),
            ("ex/t.rs", "#[path = \"b.rs\"]\npub mod back;\n"),
            ("ex/sound.rs", "fn main() {}\n"),
        ],
    );
    for address in ["/fixture#root", "/sound#main"] {
        assert!(has_address(&index, address), "missing {address}");
    }
}

#[test]
fn rust_placing_a_crate_root_keeps_the_parsed_declaration_positions() {
    let (_directory, index) = fixture_index(
        PLAIN_MANIFEST,
        &[("src/lib.rs", "pub fn first() {} pub fn last() {}")],
    );
    let path = rift_core::ProjectPath::new("src/lib.rs").expect("path");
    let view = index.symbol_view().expect("view");
    let root = SymbolAddress::parse("rift://symbol/rust/fixture").expect("root");
    let (found, total) = view
        .symbols_by_identity_page(&root, 0, 1)
        .expect("declarations");
    assert_eq!(total, 1);
    assert!(found[0].symbol.is_rust_library_root());
    for (position, name) in ["first", "last"].iter().enumerate() {
        let id = SymbolAddress::parse(&format!("rift://symbol/rust/fixture#{name}")).expect("id");
        assert_eq!(view.symbol_fqdn_at(&path, position), Some(&id));
        assert_eq!(
            index.symbol_fqdn_at(&path, position).expect("address"),
            Some(id)
        );
    }
}
