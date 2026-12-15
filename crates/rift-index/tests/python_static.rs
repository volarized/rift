//! Python static facts retain their source and resolved identities.

use super::occurrence_support;
use super::occurrence_support::{owned_occurrences, owner as occurrence_owner};

use rift_core::{SourceVisibility, TextFileInclusion};
use rift_index::{WorkspaceIndex, WorkspaceIndexLimits};

fn build(files: &[(&str, &str)]) -> (tempfile::TempDir, WorkspaceIndex) {
    let directory = tempfile::tempdir().expect("workspace");
    std::fs::write(
        directory.path().join("pyproject.toml"),
        "[project]\nname = 'probe'\nversion = '0.1.0'\n",
    )
    .expect("project metadata");
    for (path, source) in files {
        let path = directory.path().join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("source directory");
        std::fs::write(path, source).expect("source");
    }
    let index = WorkspaceIndex::build(
        directory.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("static index");
    (directory, index)
}

/// The static calls `symbol` makes, read in the local context of `main.py`.
fn static_calls(index: &WorkspaceIndex, symbol: &str) -> rift_provider::OccurrenceRead {
    use rift_protocol::{
        context::{LocalContext, ResolverInputs},
        identity::SourceAddress,
        read::{EdgeKind, EdgeProvider, TraversalDirection},
        symbol_read::SymbolCandidatesParams,
    };
    use std::collections::BTreeSet;

    let context = LocalContext::capture(
        SourceAddress::parse(
            "rift://source?namespace=local&project=app&worktree=main&path=main.py",
        )
        .expect("source"),
        ResolverInputs::default(),
    )
    .expect("context");
    let symbol: SymbolCandidatesParams =
        serde_json::from_value(serde_json::json!({ "fqdn": symbol })).expect("selection");
    let request = rift_provider::OccurrenceSelection {
        symbol,
        direction: TraversalDirection::Out,
        providers: BTreeSet::from([EdgeProvider::Static]),
        kinds: BTreeSet::from([EdgeKind::Calls]),
    };
    let publication = index
        .occurrence_publication(
            &context,
            &request.symbol,
            &[request.direction],
            &rift_index::ProviderClaims::default(),
        )
        .expect("publication");
    let catalog = index
        .symbol_candidates(&request.symbol)
        .expect("candidates");
    publication
        .read(
            &catalog,
            &context,
            &index.occurrence_evidence().expect("evidence"),
            &request,
        )
        .expect("calls")
}

/// The index of `directory` built cold, and the index rescanned from `index`.
fn reread(directory: &std::path::Path, index: &WorkspaceIndex) -> [WorkspaceIndex; 2] {
    let rebuilt = WorkspaceIndex::build(
        directory,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("rebuilt index");
    let rescanned = index
        .rescanned(&SourceVisibility::default())
        .expect("rescanned index");
    [rebuilt, rescanned]
}

/// The call sites each candidate of a read holds, in candidate order.
fn call_sites(read: &rift_provider::OccurrenceRead) -> Vec<usize> {
    read.candidates
        .iter()
        .map(|candidate| candidate.portable.len())
        .collect()
}

#[test]
fn python_call_publication_refuses_stub_only_targets() {
    use std::collections::BTreeSet;
    const RUN: &str = "rift://symbol/python/main#run";

    let main = "from mod import present, missing\ndef run():\n    present()\n    missing()\n";
    let stub = "def present() -> None: ...\ndef missing() -> None: ...\n";
    let directory = tempfile::tempdir().expect("workspace");
    for (path, text) in [
        ("main.py", main),
        ("mod.py", "def present(): pass\n"),
        ("mod.pyi", stub),
    ] {
        std::fs::write(directory.path().join(path), text).expect("source");
    }
    let index = WorkspaceIndex::build(
        directory.path(),
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )
    .expect("index");
    // The stub-only call stays unresolved: the read keeps the runtime call alone.
    let partial = static_calls(&index, RUN);
    let records = &partial.candidates[0].records;
    // The callee and call ranges of one occurrence share its key.
    let occurrences = records
        .iter()
        .map(|row| row.key.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(occurrences.len(), 1, "only the call of `present` resolves");
    assert!(records.iter().all(|row| runtime_target(&row.target)));
    std::fs::write(
        directory.path().join("mod.py"),
        "def present(): pass\ndef missing(): pass\n",
    )
    .expect("implementation");
    let [rebuilt, rescanned] = reread(directory.path(), &index);
    let answer = static_calls(&rebuilt, RUN);
    let incremental = static_calls(&rescanned, RUN);
    assert_eq!(answer.candidates[0].portable.len(), 2);
    assert_eq!(
        answer.candidates[0].portable,
        incremental.candidates[0].portable
    );
    assert!(
        answer.candidates[0]
            .records
            .iter()
            .all(|row| runtime_target(&row.target))
    );
}

#[test]
fn python_failed_module_lookups_resolve_once_the_module_appears_and_fail_once_it_goes() {
    const GO: &str = "rift://symbol/python/main#go";
    let (directory, index) = build(&[(
        "main.py",
        "from pkg.leaf import run\ndef go():\n    run()\n",
    )]);
    assert_eq!(call_sites(&static_calls(&index, GO)), [0]);
    let leaf = directory.path().join("pkg/leaf.py");
    std::fs::create_dir_all(leaf.parent().expect("package")).expect("package directory");
    std::fs::write(&leaf, "def run(): pass\n").expect("module");
    let [rebuilt, rescanned] = reread(directory.path(), &index);
    let cold = static_calls(&rebuilt, GO);
    assert_eq!(call_sites(&cold), [1], "the appeared module binds the call");
    assert_eq!(
        static_calls(&rescanned, GO).candidates[0].portable,
        cold.candidates[0].portable
    );
    std::fs::remove_file(&leaf).expect("module removed");
    let [rebuilt, rescanned] = reread(directory.path(), &rescanned);
    assert_eq!(call_sites(&static_calls(&rebuilt, GO)), [0]);
    assert_eq!(call_sites(&static_calls(&rescanned, GO)), [0]);
}

/// Whether a call target lies in the runtime module `mod.py`, not its stub.
fn runtime_target(target: &rift_protocol::occurrence::OccurrenceTarget) -> bool {
    target.source.as_ref().is_some_and(|source| {
        matches!(source.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "mod.py")
    })
}

#[test]
fn test_python_reexports_keep_the_written_module_and_terminal_import() {
    let source = "from __future__ import annotations\nimport typing\n\nif typing.TYPE_CHECKING:\n    from .barrel import Settings as Selected, Other\n\ndef enabled(record: Selected) -> bool:\n    return record.enabled\n";
    let direct_source = "from .model import Settings\n";
    let refused =
        "from .shadowed import Settings as Shadowed\nfrom .cycle_a import Settings as Cyclic\n";
    let (_directory, index) = build(&[
        ("pkg/__init__.py", ""),
        (
            "pkg/model.py",
            "class Settings:\n    enabled: bool = True\nclass Other: pass\n",
        ),
        (
            "pkg/barrel.py",
            "from .model import Settings as Settings, Other as Other\n",
        ),
        ("pkg/use.py", source),
        ("pkg/direct.py", direct_source),
        (
            "pkg/shadowed.py",
            "from .model import Settings as Settings\nSettings = []\n",
        ),
        (
            "pkg/cycle_a.py",
            "from .cycle_b import Settings as Settings\n",
        ),
        (
            "pkg/cycle_b.py",
            "from .cycle_a import Settings as Settings\n",
        ),
        ("pkg/refused.py", refused),
    ]);
    let prefix = "rift://symbol/python/pkg/";
    for (kind, owner, target, spelling) in [
        ("imports", "use", "barrel", ".barrel"),
        ("imports", "use", "model#Settings", "Selected"),
        ("imports", "use", "model#Other", "Other"),
        ("has_type", "use#enabled", "model#Settings", "Selected"),
        (
            "reads",
            "use#enabled",
            "model#Settings/enabled",
            "record.enabled",
        ),
    ] {
        let from = format!("{prefix}{owner}");
        let to = format!("{prefix}{target}");
        let mut matches = owned_occurrences(&index).into_iter().filter(|edge| {
            edge.kind.0 == kind
                && occurrence_owner(edge).as_str() == from
                && edge.target.candidate.owner.as_str() == to
        });
        let edge = matches.next().expect("stored authored edge");
        assert!(matches.next().is_none());
        let binding = occurrence_support::binding(&edge.source);
        assert_eq!(binding.unit().key().as_str(), "pkg/use.py");
        let start = usize::try_from(binding.range().start()).expect("source start");
        let end = usize::try_from(binding.range().end()).expect("source end");
        assert_eq!(&source[start..end], spelling);
    }
    let mut direct = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            edge.kind.0 == "imports" && occurrence_support::path(&edge.source) == "pkg/direct.py"
        })
        .map(|edge| {
            assert_eq!(occurrence_owner(&edge).as_str(), format!("{prefix}direct"));
            let range = occurrence_support::binding(&edge.source).range();
            let start = usize::try_from(range.start()).expect("source start");
            let end = usize::try_from(range.end()).expect("source end");
            (start, end, edge.target.candidate.owner.as_str().to_owned())
        })
        .collect::<Vec<_>>();
    direct.sort_unstable();
    assert_eq!(
        direct,
        [
            (5, 11, format!("{prefix}model")),
            (19, 27, format!("{prefix}model#Settings")),
        ]
    );
    assert_eq!(
        (&direct_source[5..11], &direct_source[19..27]),
        (".model", "Settings")
    );
    for edge in owned_occurrences(&index).into_iter().filter(|edge| {
        edge.kind.0 == "imports" && occurrence_support::path(&edge.source) == "pkg/refused.py"
    }) {
        let range = occurrence_support::binding(&edge.source).range();
        let start = usize::try_from(range.start()).expect("source start");
        let end = usize::try_from(range.end()).expect("source end");
        assert!(![".shadowed", ".cycle_a"].contains(&&refused[start..end]));
    }
}

#[test]
fn test_python_generic_mro_stores_the_ordered_local_target() {
    let source = "from typing import Generic, TypeVar\nT = TypeVar('T')\nclass Root:\n    def leaf(self): return 1\nclass Left(Generic[T], Root): pass\nclass Right(Generic[T]):\n    def leaf(self): return 2\nclass Child(Left[T], Right[T]):\n    def use(self): return self.leaf()\n";
    let (_directory, index) = build(&[("main.py", source)]);
    let calls = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            edge.kinds[0].as_ref() == "calls"
                && occurrence_owner(edge).as_str() == "rift://symbol/python/main#Child/use"
        })
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].target.candidate.owner.as_str(),
        "rift://symbol/python/main#Right/leaf"
    );
    let binding = occurrence_support::binding(&calls[0].source);
    let start = usize::try_from(binding.range().start()).expect("start");
    let end = usize::try_from(binding.range().end()).expect("end");
    assert_eq!(&source[start..end], "self.leaf()");
}

#[test]
fn test_python_generic_ancestry_stores_inherited_calls_and_overrides() {
    let source = "import typing as t\nT = t.TypeVar('T')\nclass Base(t.Generic[T]):\n    def leaf(self): pass\n    def report(self): pass\nclass Middle(Base[T], t.Generic[T]): pass\nclass Child(Middle[T], t.Generic[T]):\n    def report(self): return super().report()\n    def use(self): return self.leaf()\n";
    let (_directory, index) = build(&[("main.py", source)]);
    for (kind, from, to, spelling) in [
        ("calls", "Child/report", "Base/report", "super().report()"),
        ("calls", "Child/use", "Base/leaf", "self.leaf()"),
        ("overrides", "Child/report", "Base/report", "report"),
    ] {
        let edge = owned_occurrences(&index)
            .into_iter()
            .find(|edge| {
                edge.kinds[0].as_ref() == kind
                    && occurrence_owner(edge).as_str()
                        == format!("rift://symbol/python/main#{from}")
                    && edge.target.candidate.owner.as_str()
                        == format!("rift://symbol/python/main#{to}")
            })
            .expect("stored inherited member");
        let binding = occurrence_support::binding(&edge.source);
        let start = usize::try_from(binding.range().start()).expect("start");
        let end = usize::try_from(binding.range().end()).expect("end");
        assert_eq!(&source[start..end], spelling);
        assert_eq!(binding.unit().key().as_str(), "main.py");
    }
}

#[test]
fn test_python_overloads_store_implementation_calls_and_returned_receivers() {
    let source = "from typing import overload\nclass Item:\n    def leaf(self): pass\n@overload\ndef build(value: int) -> Item: ...\n@overload\ndef build(value: str) -> Item: ...\ndef build(value) -> Item: return Item()\ndef use():\n    item = build(1)\n    item.leaf()\n";
    let (_directory, index) = build(&[("main.py", source)]);
    for (target, spelling) in [("build", "build(1)"), ("Item/leaf", "item.leaf()")] {
        let edge = owned_occurrences(&index)
            .into_iter()
            .find(|edge| {
                edge.kinds[0].as_ref() == "calls"
                    && occurrence_owner(edge).as_str() == "rift://symbol/python/main#use"
                    && edge.target.candidate.owner.as_str()
                        == format!("rift://symbol/python/main#{target}")
            })
            .expect("stored resolved call");
        let range = occurrence_support::binding(&edge.source).range();
        let start = usize::try_from(range.start()).expect("call start");
        let end = usize::try_from(range.end()).expect("call end");
        assert_eq!(&source[start..end], spelling);
        assert_eq!(occurrence_support::path(&edge.source), "main.py");
    }
}

#[test]
fn test_python_property_returns_store_calls_and_property_reads() {
    let source = "class Item:\n    def read(self): pass\nclass Owner:\n    @property\n    def item(self) -> Item: return Item()\n    def use(self): return self.item.read()\ndef use(owner: Owner): return owner.item.read()\ndef invalid(): return Owner.item.read()\n";
    let (_directory, index) = build(&[("main.py", source)]);
    let calls = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            edge.kinds[0].as_ref() == "calls"
                && edge.target.candidate.owner.as_str() == "rift://symbol/python/main#Item/read"
        })
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2, "{:?}", owned_occurrences(&index));
    for edge in calls {
        assert!(
            [
                "rift://symbol/python/main#Owner/use",
                "rift://symbol/python/main#use"
            ]
            .contains(&occurrence_owner(&edge).as_str())
        );
        let binding = occurrence_support::binding(&edge.source);
        assert_eq!(binding.unit().key().as_str(), "main.py");
        let start = usize::try_from(binding.range().start()).expect("source start");
        let end = usize::try_from(binding.range().end()).expect("source end");
        assert!(["self.item.read()", "owner.item.read()"].contains(&&source[start..end]));
    }
    assert!(
        owned_occurrences(&index)
            .into_iter()
            .any(|edge| edge.kinds[0].as_ref() == "reads"
                && edge.target.candidate.owner.as_str() == "rift://symbol/python/main#Owner/item")
    );
}

#[test]
fn test_python_wildcard_import_stores_the_module_and_explicit_alias() {
    let source = "from .leaf import *\ndef use(): return leaf()\n";
    let (_directory, index) = build(&[
        ("pkg/__init__.py", source),
        ("pkg/leaf.py", "value = 1\ndef leaf(): pass\n"),
        ("bridge.py", "from pkg.leaf import value as value\n"),
    ]);
    let mut imported = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            edge.kinds[0].as_ref() == "imports"
                && occurrence_owner(edge).as_str() == "rift://symbol/python/pkg"
                && edge.target.candidate.owner.as_str() == "rift://symbol/python/pkg/leaf"
        })
        .map(|edge| {
            let binding = occurrence_support::binding(&edge.source);
            assert_eq!(binding.unit().key().as_str(), "pkg/__init__.py");
            let start = usize::try_from(binding.range().start()).expect("source start");
            let end = usize::try_from(binding.range().end()).expect("source end");
            (start, end)
        })
        .collect::<Vec<_>>();
    imported.sort_unstable();
    let expected = [".leaf", "*"].map(|written| {
        let start = source.find(written).expect("written import segment");
        (start, start + written.len())
    });
    assert_eq!(imported, expected);
    for (kind, from) in [
        ("imports", "rift://symbol/python/bridge"),
        ("aliases", "rift://symbol/python/bridge#value"),
    ] {
        assert!(
            owned_occurrences(&index).into_iter().any(|edge| {
                edge.kinds[0].as_ref() == kind
                    && occurrence_owner(&edge).as_str() == from
                    && edge.target.candidate.owner.as_str() == "rift://symbol/python/pkg/leaf#value"
            }),
            "{kind}: {:?}",
            owned_occurrences(&index)
        );
    }
    // The star import binds the module's public function.
    let calls = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| edge.kinds[0].as_ref() == "calls")
        .map(|edge| {
            (
                occurrence_owner(&edge).as_str().to_owned(),
                edge.target.candidate.owner.as_str().to_owned(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [(
            "rift://symbol/python/pkg#use".to_owned(),
            "rift://symbol/python/pkg/leaf#leaf".to_owned()
        )]
    );
}

#[test]
fn test_python_overloads_do_not_store_replaced_slots() {
    let source = "from typing import overload\nclass Owner:\n    @overload\n    def build(self, value: int): ...\n    def build(self, value): pass\nOwner.build = unknown\ndef use(owner: Owner): owner.build(1)\n";
    let (_directory, index) = build(&[("main.py", source)]);
    assert!(
        owned_occurrences(&index)
            .into_iter()
            .all(|edge| edge.kinds[0].as_ref() != "calls"
                || edge.target.candidate.owner.as_str() != "rift://symbol/python/main#Owner/build")
    );
}

#[test]
fn test_python_package_self_imports_store_submodule_imports_and_calls() {
    let package = "from . import leaf\n";
    let sibling = "from . import leaf\ndef use(): return leaf.target()\n";
    let (_directory, index) = build(&[
        ("pkg/__init__.py", package),
        ("pkg/leaf.py", "def target(): pass\n"),
        ("pkg/sibling.py", sibling),
    ]);
    for (kind, from, to, path, source, spelling) in [
        (
            "imports",
            "pkg",
            "pkg/leaf",
            "pkg/__init__.py",
            package,
            "leaf",
        ),
        (
            "imports",
            "pkg/sibling",
            "pkg/leaf",
            "pkg/sibling.py",
            sibling,
            "leaf",
        ),
        (
            "calls",
            "pkg/sibling#use",
            "pkg/leaf#target",
            "pkg/sibling.py",
            sibling,
            "leaf.target()",
        ),
    ] {
        let edge = owned_occurrences(&index)
            .into_iter()
            .find(|edge| {
                edge.kinds[0].as_ref() == kind
                    && occurrence_owner(edge).as_str() == format!("rift://symbol/python/{from}")
                    && edge.target.candidate.owner.as_str() == format!("rift://symbol/python/{to}")
            })
            .unwrap_or_else(|| panic!("{kind} {from} -> {to}: {:?}", owned_occurrences(&index)));
        let binding = occurrence_support::binding(&edge.source);
        assert_eq!(binding.unit().key().as_str(), path);
        let start = usize::try_from(binding.range().start()).expect("start");
        let end = usize::try_from(binding.range().end()).expect("end");
        assert_eq!(&source[start..end], spelling);
    }
}

fn stored(
    index: &WorkspaceIndex,
    source: &str,
    kind: &str,
    from: &str,
    to: &str,
) -> Option<String> {
    let edge = owned_occurrences(index).into_iter().find(|edge| {
        edge.kinds[0].as_ref() == kind
            && occurrence_owner(edge).as_str() == format!("rift://symbol/python/{from}")
            && edge.target.candidate.owner.as_str() == format!("rift://symbol/python/{to}")
    })?;
    let range = occurrence_support::binding(&edge.source).range();
    let start = usize::try_from(range.start()).ok()?;
    let end = usize::try_from(range.end()).ok()?;
    Some(source[start..end].to_owned())
}

#[test]
fn test_python_callable_aliases_store_calls_and_class_bases() {
    let source = "def target(): pass\nclass Base:\n    def leaf(self): pass\nalias = target\nKind = Base\ndef aliased(): return alias()\ndef built(): return Kind()\nclass Child(Kind):\n    def use(self): return self.leaf()\nruntime = unknown.attr\nclass Other(runtime): pass\n";
    let (_directory, index) = build(&[("main.py", source)]);
    for (kind, from, to, spelling) in [
        ("calls", "main#aliased", "main#target", "alias()"),
        ("calls", "main#built", "main#Base", "Kind()"),
        ("extends", "main#Child", "main#Base", "Kind"),
        ("calls", "main#Child/use", "main#Base/leaf", "self.leaf()"),
    ] {
        assert_eq!(
            stored(&index, source, kind, from, to).as_deref(),
            Some(spelling),
            "{kind} {from} -> {to}: {:?}",
            owned_occurrences(&index)
        );
    }
    assert!(owned_occurrences(&index).into_iter().all(|edge| {
        edge.kinds[0].as_ref() != "extends"
            || occurrence_owner(&edge).as_str() != "rift://symbol/python/main#Other"
    }));
}

#[test]
fn test_python_bare_decorators_store_calls() {
    let source = "def decorate(fn=None): return fn\n@decorate\ndef bare(): return 1\n@decorate()\ndef called(): return 2\nclass Owner:\n    @property\n    def value(self): return 1\n";
    let (_directory, index) = build(&[("main.py", source)]);
    for (from, spelling) in [("main#bare", "decorate"), ("main#called", "decorate()")] {
        assert_eq!(
            stored(&index, source, "calls", from, "main#decorate").as_deref(),
            Some(spelling),
            "{from}: {:?}",
            owned_occurrences(&index)
        );
    }
    assert!(
        owned_occurrences(&index)
            .into_iter()
            .filter(|edge| edge.kinds[0].as_ref() == "calls"
                && edge.target.source.as_ref().is_some_and(|source| matches!(
                    source.namespace(),
                    rift_protocol::identity::SourceNamespace::Local
                )))
            .all(
                |edge| edge.target.candidate.owner.as_str() == "rift://symbol/python/main#decorate"
            )
    );
    // `@property` calls the standard-library builtin, never a local declaration (D23).
    assert!(
        owned_occurrences(&index)
            .into_iter()
            .any(|edge| edge.kinds[0].as_ref() == "calls"
                && edge.target.candidate.owner.as_str()
                    == "rift://symbol/python/builtins#property")
    );
}

#[test]
fn test_python_rebound_locals_and_property_setters_store_member_facts() {
    let source = "class Response:\n    @property\n    def elapsed(self): return 1\n    @elapsed.setter\n    def elapsed(self, value): pass\n    def close(self): pass\ndef fetch() -> Response: return Response()\ndef send(response: Response):\n    response.elapsed = 2\n    while response:\n        response.close()\n        response = fetch()\n";
    let (_directory, index) = build(&[("main.py", source)]);
    for (kind, to, spelling) in [
        ("writes", "main#Response/elapsed", "response.elapsed"),
        ("calls", "main#Response/close", "response.close()"),
    ] {
        assert_eq!(
            stored(&index, source, kind, "main#send", to).as_deref(),
            Some(spelling),
            "{kind} -> {to}: {:?}",
            owned_occurrences(&index)
        );
    }
}

#[test]
fn test_python_reads_before_a_later_rebinding_store_member_facts() {
    let source = "class Item:\n    value = 0\n    def leaf(self): pass\ndef make() -> Item: return Item()\ndef use(items):\n    item = make()\n    item.value = 1\n    item.leaf()\n    item = items.pop()\n    return item\n";
    let (_directory, index) = build(&[("main.py", source)]);
    for (kind, to, spelling) in [
        ("writes", "main#Item/value", "item.value"),
        ("calls", "main#Item/leaf", "item.leaf()"),
    ] {
        assert_eq!(
            stored(&index, source, kind, "main#use", to).as_deref(),
            Some(spelling),
            "{kind} -> {to}: {:?}",
            owned_occurrences(&index)
        );
    }
}

#[test]
fn test_python_conditional_receivers_store_calls_before_and_after_a_none_reset() {
    let source = "class Item:\n    def start(self): pass\n    def stop(self): pass\ndef use(enabled):\n    first: Item | None = None\n    second: Item | None = None\n    if enabled:\n        first = Item()\n        second = Item()\n        try:\n            first.start()\n            second.start()\n        except OSError:\n            first = second = None\n            first.start()\n    if first is not None:\n        first.stop()\n    if second is not None:\n        second.stop()\n";
    let (_directory, index) = build(&[("main.py", source)]);
    let mut calls = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            edge.kinds[0].as_ref() == "calls"
                && occurrence_owner(edge).as_str() == "rift://symbol/python/main#use"
                && edge
                    .target
                    .candidate
                    .owner
                    .as_str()
                    .starts_with("rift://symbol/python/main#Item/")
        })
        .map(|edge| {
            let occurrence = occurrence_support::binding(&edge.source);
            assert_eq!(occurrence.unit().key().as_str(), "main.py");
            let start = usize::try_from(occurrence.range().start()).expect("start");
            let end = usize::try_from(occurrence.range().end()).expect("end");
            (start, end, edge.target.candidate.owner.as_str().to_owned())
        })
        .collect::<Vec<_>>();
    let expected = [
        ("first.start()", "rift://symbol/python/main#Item/start"),
        ("second.start()", "rift://symbol/python/main#Item/start"),
        ("first.stop()", "rift://symbol/python/main#Item/stop"),
        ("second.stop()", "rift://symbol/python/main#Item/stop"),
    ]
    .map(|(spelling, target)| {
        let start = source.find(spelling).expect("first written call");
        (start, start + spelling.len(), target.to_owned())
    });
    calls.sort_unstable();
    assert_eq!(calls, expected);
}

#[test]
fn test_python_rebound_classes_optional_receivers_and_conditional_methods_store_facts() {
    let connection = "def wrap(cls): return cls\nclass Base:\n    def connect(self) -> int: return 1\nclass Secure(Base):\n    def connect(self) -> int: return 2\nSecure = wrap(Secure)\n";
    let socks = "from .connection import Secure\nclass Tunnel(Secure):\n    def connect(self) -> int: return super().connect()\ndef build() -> int: return Secure().connect()\n";
    let patch = "import pkg.connection\nclass Replacement:\n    pass\ndef inject() -> None:\n    pkg.connection.Base = Replacement\n";
    let optional = "import typing as t\nclass Item:\n    def read(self) -> int: return 1\ndef use(item: t.Optional[Item]) -> int:\n    return item.read() if item is not None else 0\n";
    let conditional = "import sys\nclass Conn:\n    def close(self) -> None: pass\n    if sys.version_info < (3, 99):\n        def tunnel(self) -> None:\n            self.close()\n";
    let (_directory, index) = build(&[
        ("pkg/__init__.py", ""),
        ("pkg/connection.py", connection),
        ("pkg/socks.py", socks),
        ("pkg/patch.py", patch),
        ("pkg/optional.py", optional),
        ("pkg/conditional.py", conditional),
    ]);
    for (source, kind, from, to, spelling) in [
        (
            socks,
            "extends",
            "pkg/socks#Tunnel",
            "pkg/connection#Secure",
            "Secure",
        ),
        (
            socks,
            "calls",
            "pkg/socks#Tunnel/connect",
            "pkg/connection#Secure/connect",
            "super().connect()",
        ),
        (
            socks,
            "calls",
            "pkg/socks#build",
            "pkg/connection#Secure/connect",
            "Secure().connect()",
        ),
        (
            patch,
            "writes",
            "pkg/patch#inject",
            "pkg/connection#Base",
            "pkg.connection.Base",
        ),
        (
            optional,
            "calls",
            "pkg/optional#use",
            "pkg/optional#Item/read",
            "item.read()",
        ),
        (
            conditional,
            "calls",
            "pkg/conditional#Conn/tunnel",
            "pkg/conditional#Conn/close",
            "self.close()",
        ),
    ] {
        assert_eq!(
            stored(&index, source, kind, from, to).as_deref(),
            Some(spelling),
            "{kind} {from} -> {to}: {:?}",
            owned_occurrences(&index)
        );
    }
}

#[test]
fn test_python_declared_container_elements_store_calls_alone() {
    let probe = "class Item:\n    def leaf(self): return 1\ndef values() -> list[Item]: return []\ndef use():\n    for value in values():\n        value.leaf()\n";
    let unpacked = "class Item:\n    def leaf(self): return 1\nclass Other:\n    def leaf(self): return 2\ndef use(pairs: list[tuple[str, Item]]):\n    for name, item in pairs:\n        item.leaf()\ndef refused(pairs: list[tuple[str, int, Item]]):\n    for name, item in pairs:\n        item.leaf()\n";
    let (_directory, index) = build(&[("probe.py", probe), ("unpacked.py", unpacked)]);
    for (source, module, spelling) in [
        (probe, "probe", "value.leaf"),
        (unpacked, "unpacked", "item.leaf"),
    ] {
        let use_ = format!("{module}#use");
        let leaf = format!("{module}#Item/leaf");
        assert_eq!(
            stored(&index, source, "calls", &use_, &leaf),
            Some(format!("{spelling}()")),
            "{:?}",
            owned_occurrences(&index)
        );
        assert_eq!(stored(&index, source, "reads", &use_, &leaf), None);
    }
    assert!(owned_occurrences(&index).into_iter().all(|edge| {
        !occurrence_owner(&edge).as_str().ends_with("#refused")
            || !["calls", "reads"].contains(&edge.kinds[0].as_ref())
    }));
    assert!(owned_occurrences(&index).into_iter().all(|edge| {
        !edge
            .target
            .candidate
            .owner
            .as_str()
            .ends_with("#Other/leaf")
            || edge.kinds[0].as_ref() == "contains"
    }));
}

fn written_type_fixture(source: &str) -> (tempfile::TempDir, WorkspaceIndex) {
    build(&[
        ("p/__init__.py", "from . import a as exported\n"),
        (
            "p/a.py",
            "class Base:\n    class Inner: pass\ndef call(): pass\nAlias = Base\n",
        ),
        ("p/sub/__init__.py", ""),
        ("p/sub/deep.py", "class Deep: pass\n"),
        ("use.py", source),
    ])
}

/// The stored `has_type` and `reads` edges from the declarations of `use.py`, as
/// `kind from -> to` without the package prefix.
fn written_types(source: &str) -> Vec<String> {
    let (_directory, index) = written_type_fixture(source);
    let mut found = owned_occurrences(&index)
        .into_iter()
        .filter(|edge| {
            matches!(
                edge.kinds[0],
                rift_protocol::read::EdgeKind::HasType | rift_protocol::read::EdgeKind::Reads
            )
        })
        .filter_map(|edge| {
            let name = |id: &str| id.rsplit_once("/python/").map(|(_, name)| name.to_owned());
            let from = name(occurrence_owner(&edge).as_str())?;
            let to = name(edge.target.candidate.owner.as_str())?;
            let from = from.strip_prefix("use#")?.to_owned();
            to.starts_with("p/")
                .then(|| format!("{:?} {from} -> {to}", edge.kinds[0]))
        })
        .collect::<Vec<_>>();
    found.sort();
    found.dedup();
    found
}

#[test]
fn test_python_dotted_annotations_have_the_type_and_read_the_module() {
    // #1089: only the last name of a dotted annotation or base is a type of the declaration;
    // the interpreter reads each module and class before it.
    let typed = ["HasType g -> p/a#Base"];
    let read = ["HasType g -> p/a#Base", "Reads g -> p/a"];
    let deep = [
        "HasType g -> p/sub/deep#Deep",
        "Reads g -> p/sub",
        "Reads g -> p/sub/deep",
    ];
    for (source, expected) in [
        ("import p.a\ndef g(v: p.a.Base) -> None: pass\n", &read[..]),
        ("import p.a\ndef g() -> p.a.Base: pass\n", &read),
        ("import p.a\ndef g(*v: p.a.Base): pass\n", &read),
        ("import p.a\ndef g(v: p.a.Base | None): pass\n", &read),
        (
            "import p.a\nfrom typing import Optional\ndef g(v: Optional[p.a.Base]): pass\n",
            &read,
        ),
        (
            "import p.a\nfrom typing import Union\ndef g(v: Union[int, list[p.a.Base]]): pass\n",
            &read,
        ),
        (
            "import p.a\nfrom typing import Callable\ndef g(v: Callable[[p.a.Base], int]): pass\n",
            &read,
        ),
        (
            "import p.sub.deep\ndef g(v: p.sub.deep.Deep): pass\n",
            &deep,
        ),
        // A quoted annotation is not evaluated, and one name is read by no attribute.
        ("import p.a\ndef g(v: 'p.a.Base'): pass\n", &typed),
        (
            "import p.a\nfrom typing import Optional\ndef g(v: Optional['p.a.Base']): pass\n",
            &typed,
        ),
        ("import p.a as m\ndef g(v: m.Base): pass\n", &read),
        ("from p import a\ndef g(v: a.Base): pass\n", &read),
        ("from p import a as m\ndef g(v: m.Base): pass\n", &read),
        (
            "import p\ndef g(v: p.exported.Base): pass\n",
            &["HasType g -> p/a#Base", "Reads g -> p/a"],
        ),
        (
            "from p import a\ndef g(v: a.Base.Inner): pass\n",
            &[
                "HasType g -> p/a#Base/Inner",
                "Reads g -> p/a",
                "Reads g -> p/a#Base",
            ],
        ),
        (
            "from p import a\ndef g(v: a.Alias): pass\n",
            &["HasType g -> p/a#Alias", "Reads g -> p/a"],
        ),
        // A module or a function is no type, whatever spells it.
        ("from p import a\ndef g(v: a): pass\n", &[]),
        ("import p.a as m\ndef g(v: m): pass\n", &[]),
        ("import p.a\ndef g(v: p.a): pass\n", &[]),
        ("import p.a\ndef g(v: 'p.a'): pass\n", &[]),
        ("from p import a\ndef g(v: a.call): pass\n", &[]),
        ("from p.a import call\ndef g(v: call): pass\n", &[]),
        // Bases and the metaclass of a class.
        ("import p.a\nclass g(p.a.Base): pass\n", &read),
        ("from p import a\nclass g(a.Base): pass\n", &read),
        ("import p.a\nclass g(list[p.a.Base]): pass\n", &read),
        ("import p.a\nclass g(metaclass=p.a.Base): pass\n", &read),
        ("import p.a\ng: p.a.Base\n", &read),
        ("import p.a\ng: p.a.Base = None\n", &read),
    ] {
        assert_eq!(written_types(source), expected, "{source}");
    }
}

#[test]
fn test_python_aliased_annotation_reads_its_written_module_qualifier() {
    for (source, written) in [
        ("import p.a as m\ndef g(v: m.Base): pass\n", "m.Base"),
        ("from p import a\ndef g(v: a.Base): pass\n", "a.Base"),
        ("from p import a as m\ndef g(v: m.Base): pass\n", "m.Base"),
        ("from p import a\nclass g(a.Base): pass\n", "a.Base"),
        (
            "from p import a\ndef g(v: a.Base.Inner): pass\n",
            "a.Base.Inner",
        ),
        ("from p import a\ndef g(v: a.Alias): pass\n", "a.Alias"),
    ] {
        let (_directory, index) = written_type_fixture(source);
        let start = source.find(written).expect("written type");
        let length = written.split_once('.').expect("qualified type").0.len();
        let occurrences = owned_occurrences(&index)
            .into_iter()
            .filter(|edge| {
                edge.kinds[0].as_ref() == "reads"
                    && occurrence_owner(edge).as_str() == "rift://symbol/python/use#g"
                    && edge.target.candidate.owner.as_str() == "rift://symbol/python/p/a"
            })
            .map(|edge| {
                let site = occurrence_support::binding(&edge.source);
                assert_eq!(site.unit().key().as_str(), "use.py");
                (
                    usize::try_from(site.range().start()).expect("source start"),
                    usize::try_from(site.range().end()).expect("source end"),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(occurrences, [(start, start + length)], "{source}");
    }
}

#[test]
fn python_namespace_portions_merge_across_projects() {
    const PROJECT: &str = "[project]\nname = 'part'\nversion = '0.1.0'\n";
    let (_directory, index) = build(&[
        ("a/pyproject.toml", PROJECT),
        ("a/ns/left.py", "def left(): pass\n"),
        ("b/pyproject.toml", PROJECT),
        (
            "b/ns/right.py",
            "from ns.left import left\ndef right():\n    left()\n",
        ),
    ]);
    assert!(
        owned_occurrences(&index).into_iter().any(|edge| {
            edge.kinds.contains(&rift_protocol::read::EdgeKind::Calls)
                && occurrence_owner(&edge).as_str() == "rift://symbol/python/ns/right#right"
                && edge.target.candidate.owner.as_str() == "rift://symbol/python/ns/left#left"
        }),
        "{:?}",
        owned_occurrences(&index)
    );
}
