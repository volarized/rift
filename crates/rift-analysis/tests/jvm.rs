//! Public JVM declarations and retained calls across source edits.

#![cfg(feature = "collector")]

use rift_analysis::{
    ExactPackageLimits, IndexedFile, ModulePlacementInput, PackageSource, WorkspaceSemantics,
};
use rift_core::ProjectPath;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace};
use rift_syntax::ShippedLanguage;

use super::static_analysis_incremental::document;

fn workspace(
    files: &[&IndexedFile],
    revision: u64,
    previous: Option<&WorkspaceSemantics>,
) -> WorkspaceSemantics {
    let language = ShippedLanguage::Java.language();
    let sources = files
        .iter()
        .map(|file| PackageSource::new(file.path(), file.source()).with_identity(file.file_key()))
        .collect::<Vec<_>>();
    let input = ModulePlacementInput::project(
        &SymbolNamespace::Local,
        &language,
        &sources,
        &[],
        &[],
        ExactPackageLimits::new(32, 262_144),
    )
    .expect("namespace");
    WorkspaceSemantics::prepare_captured_project_facts_after(input, files, revision, previous)
        .expect("JVM declarations")
        .build(previous.map(WorkspaceSemantics::graph))
        .expect("JVM semantics")
        .semantics
}

#[test]
fn jvm_edits_reuse_unrelated_calls_and_match_cold_results() {
    for (path, before, after, other, other_text, target) in [
        (
            "Client.java",
            "class Client { void run() { stop(); } void stop() {} }",
            "class Client { void run() { stop(); stop(); } void stop() {} }",
            "Other.java",
            "class Other { void run() { stop(); } void stop() {} }",
            "rift://symbol/java#Client/stop",
        ),
        (
            "Client.kt",
            "class Client { fun run() { stop() }\nfun stop() {} }",
            "class Client { fun run() { stop(); stop() }\nfun stop() {} }",
            "Other.kt",
            "class Other { fun run() { stop() }\nfun stop() {} }",
            "rift://symbol/kotlin#Client/stop",
        ),
    ] {
        let old = document(path, before);
        let edited = document(path, after);
        let stable = document(other, other_text);
        let previous = workspace(&[&old, &stable], 1, None);
        let next = workspace(&[&edited, &stable], 2, Some(&previous));
        let cold = workspace(&[&edited, &stable], 2, None);
        let target = SymbolAddress::parse(target).expect("target address");
        assert_eq!(
            next.static_usages(&target).collect::<Vec<_>>(),
            cold.static_usages(&target).collect::<Vec<_>>()
        );
        assert_eq!(next.static_usages(&target).count(), 2);
        assert!(
            next.shares_static_pass_with(
                &previous,
                &ProjectPath::new(other).expect("unchanged path")
            )
        );
        assert_eq!(next.graph().records(), cold.graph().records());
    }
}

#[test]
fn jvm_package_declarations_retain_containment_and_distinct_overloads() {
    let file = document(
        "Client.java",
        "package sample; class Client { void run(int value) {} void run(String value) {} }",
    );
    let semantics = workspace(&[&file], 1, None);
    let identities = semantics
        .graph()
        .records()
        .iter()
        .filter_map(|record| record.identity())
        .map(|identity| identity.as_str().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        identities.len(),
        file.syntax().symbols().len(),
        "{identities:?}"
    );
    assert!(identities.contains("rift://symbol/java/sample#Client/run"));
    let graph = semantics.graph();
    assert!(
        graph
            .records()
            .iter()
            .flat_map(rift_core::SymbolRecord::contributions)
            .filter_map(|key| graph.contribution(key)?.facts()?.container_reference())
            .any(|container| container.symbol().as_str().contains("Client"))
    );
}

#[test]
fn jvm_missing_package_members_are_resolved_when_a_source_is_added_and_removed() {
    for (caller_path, caller_source, leaf_path, leaf_source, target) in [
        (
            "Client.java",
            "package sample; class Client { void run() { Peer.work(); } }",
            "Peer.java",
            "package sample; class Peer { static void work() {} }",
            "rift://symbol/java/sample#Peer/work",
        ),
        (
            "Client.kt",
            "package sample\nfun run() { work() }\n",
            "Peer.kt",
            "package sample\nfun work() {}\n",
            "rift://symbol/kotlin/sample#PeerKt/work",
        ),
    ] {
        let caller = document(caller_path, caller_source);
        let leaf = document(leaf_path, leaf_source);
        let target = SymbolAddress::parse(target).expect("target address");
        let absent = workspace(&[&caller], 1, None);
        let present = workspace(&[&caller, &leaf], 2, Some(&absent));
        let cold = workspace(&[&caller, &leaf], 2, None);
        assert_eq!(
            present.static_usages(&target).collect::<Vec<_>>(),
            cold.static_usages(&target).collect::<Vec<_>>()
        );
        assert_eq!(present.static_usages(&target).count(), 1);
        let removed = workspace(&[&caller], 3, Some(&present));
        assert_eq!(removed.static_usages(&target).count(), 0);
    }
}

#[test]
fn jvm_body_edits_reuse_every_class_reader_but_base_edits_replay_them() {
    for (extension, base_source, body_source, changed_base, client_source, target_address) in [
        (
            "java",
            "package sample; class Base { void run() { int value = 1; } }",
            "package sample; class Base { void run() { int value = 2; } }",
            "package sample; class Base extends Missing { void run() {} }",
            "package sample; class Use extends Base { void start() { run(); } }",
            "rift://symbol/java/sample#Base/run",
        ),
        (
            "kt",
            "package sample\nopen class Base { fun run() { val value = 1 } }",
            "package sample\nopen class Base { fun run() { val value = 2 } }",
            "package sample\nopen class Base : Missing() { fun run() {} }",
            "package sample\nclass Use : Base() { fun start() { run() } }",
            "rift://symbol/kotlin/sample#Base/run",
        ),
    ] {
        let base_path = format!("Base.{extension}");
        let base = document(&base_path, base_source);
        let body = document(&base_path, body_source);
        let heritage = document(&base_path, changed_base);
        let clients = (0..31)
            .map(|n| {
                document(
                    &format!("Use{n}.{extension}"),
                    &client_source.replace("class Use", &format!("class Use{n}")),
                )
            })
            .collect::<Vec<_>>();
        let mut files = vec![&base];
        files.extend(&clients);
        let previous = workspace(&files, 1, None);
        files[0] = &body;
        let next = workspace(&files, 2, Some(&previous));
        let cold = workspace(&files, 2, None);
        let target = SymbolAddress::parse(target_address).expect("target address");
        assert_eq!(next.static_usages(&target).count(), 31);
        assert_eq!(next.graph().records(), cold.graph().records());
        for client in &clients {
            assert!(
                next.shares_static_pass_with(&previous, client.path()),
                "{}",
                client.path().as_str()
            );
        }
        files[0] = &heritage;
        let changed = workspace(&files, 3, Some(&next));
        let changed_cold = workspace(&files, 3, None);
        assert_eq!(changed.static_usages(&target).count(), 0);
        assert_eq!(changed.graph().records(), changed_cold.graph().records());
        for client in &clients {
            assert!(!changed.shares_static_pass_with(&next, client.path()));
        }
    }
}

#[test]
fn changing_an_enclosing_base_replays_member_type_readers() {
    let before = document(
        "Outer.java",
        "class Outer extends P { static class Inner extends K {} }",
    );
    let after = document(
        "Outer.java",
        "class Outer extends Q { static class Inner extends K {} }",
    );
    let p = document("P.java", "class P { static class K { void run() {} } }");
    let q = document("Q.java", "class Q { static class K { void run() {} } }");
    let reader = document(
        "Use.java",
        "class Use extends Outer.Inner { void start() { run(); } }",
    );
    let previous = workspace(&[&before, &p, &q, &reader], 1, None);
    let next = workspace(&[&after, &p, &q, &reader], 2, Some(&previous));
    let cold = workspace(&[&after, &p, &q, &reader], 2, None);
    let old_target = SymbolAddress::parse("rift://symbol/java#P/K/run").expect("old target");
    let new_target = SymbolAddress::parse("rift://symbol/java#Q/K/run").expect("new target");
    assert_eq!(previous.static_usages(&old_target).count(), 1);
    assert_eq!(next.static_usages(&old_target).count(), 0);
    assert_eq!(next.static_usages(&new_target).count(), 1);
    assert!(!next.shares_static_pass_with(&previous, reader.path()));
    assert_eq!(next.graph().records(), cold.graph().records());
}

#[test]
fn jvm_parameter_edits_replay_applicability_readers() {
    let before = document("Peer.java", "class Peer { static void save(int n) {} }");
    let after = document(
        "Peer.java",
        "class Peer { static void save(int n, int m) {} }",
    );
    let reader = document("Use.java", "class Use { void start() { Peer.save(1); } }");
    let previous = workspace(&[&before, &reader], 1, None);
    let next = workspace(&[&after, &reader], 2, Some(&previous));
    let cold = workspace(&[&after, &reader], 2, None);
    let target = SymbolAddress::parse("rift://symbol/java#Peer/save").expect("target");
    assert_eq!(previous.static_usages(&target).count(), 1);
    assert_eq!(next.static_usages(&target).count(), 0);
    assert!(!next.shares_static_pass_with(&previous, reader.path()));
    assert_eq!(next.graph().records(), cold.graph().records());
}

#[test]
fn an_interface_edit_replays_both_inherited_call_targets() {
    for (extension, a_text, b_text, before, after, use_text) in [
        (
            "java",
            "interface A { String name(); }",
            "interface B { String name(); }",
            "interface Both extends A, B {}",
            "interface Both extends A, B { String name(); }",
            "class Use { void start(Both value) { value.name(); value.name(); } }",
        ),
        (
            "kt",
            "interface A { fun name(): String }",
            "interface B { fun name(): String }",
            "interface Both : A, B",
            "interface Both : A, B { override fun name(): String }",
            "fun start(value: Both) { value.name(); value.name() }",
        ),
    ] {
        let language = if extension == "java" {
            "java"
        } else {
            "kotlin"
        };
        let a = document(&format!("A.{extension}"), a_text);
        let b = document(&format!("B.{extension}"), b_text);
        let old = document(&format!("Both.{extension}"), before);
        let edited = document(&format!("Both.{extension}"), after);
        let reader = document(&format!("Use.{extension}"), use_text);
        let previous = workspace(&[&a, &b, &old, &reader], 1, None);
        let next = workspace(&[&a, &b, &edited, &reader], 2, Some(&previous));
        let cold = workspace(&[&a, &b, &edited, &reader], 2, None);
        let restored = workspace(&[&a, &b, &old, &reader], 3, Some(&next));
        for owner in ["A", "B", "Both"] {
            let target = SymbolAddress::parse(&format!("rift://symbol/{language}#{owner}/name"))
                .expect("method address");
            let inherited = usize::from(owner != "Both") * 2;
            assert_eq!(previous.static_usages(&target).count(), inherited);
            assert_eq!(restored.static_usages(&target).count(), inherited);
            assert_eq!(
                next.static_usages(&target).count(),
                usize::from(owner == "Both") * 2
            );
            assert_eq!(
                next.static_usages(&target).collect::<Vec<_>>(),
                cold.static_usages(&target).collect::<Vec<_>>()
            );
        }
        assert_eq!(next.graph().records(), cold.graph().records());
        assert!(!next.shares_static_pass_with(&previous, reader.path()));
        assert!(next.shares_static_pass_with(&previous, a.path()));
        assert!(next.shares_static_pass_with(&previous, b.path()));
        // One interface loses the method, and gets it again.
        let empty = document(&format!("B.{extension}"), "interface B {}");
        let alone = workspace(&[&a, &empty, &old, &reader], 4, Some(&restored));
        let cold = workspace(&[&a, &empty, &old, &reader], 4, None);
        let both = workspace(&[&a, &b, &old, &reader], 5, Some(&alone));
        for (owner, remaining) in [("A", 2), ("B", 0)] {
            let target = SymbolAddress::parse(&format!("rift://symbol/{language}#{owner}/name"))
                .expect("method address");
            assert_eq!(alone.static_usages(&target).count(), remaining);
            assert_eq!(cold.static_usages(&target).count(), remaining);
            assert_eq!(both.static_usages(&target).count(), 2);
        }
    }
}
