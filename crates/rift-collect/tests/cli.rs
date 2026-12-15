//! Runner entry point controls.

#![cfg(feature = "runtime")]

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command;

fn command() -> Command {
    Command::new(
        std::env::var_os("CARGO_BIN_EXE_rift-collect")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_rift-collect").into()),
    )
}

async fn run(mut command: Command) -> Output {
    command.kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .expect("runner exits before deadline")
        .expect("runner starts")
}

fn manifest(root: &Path, revision: u64) -> std::path::PathBuf {
    let path = root.join("sources.json");
    std::fs::write(root.join("entry.py"), "f()").expect("fixture source");
    std::fs::write(
        &path,
        json!({
            "producer": "fixture.calls",
            "revision": revision,
            "context": {"compiler": "fixture", "selection": 1},
            "category": "calls",
            "sources": [{
                "unit": "rift://source?namespace=local&path=entry.py",
                "path": "entry.py",
                "filename": "entry.py"
            }]
        })
        .to_string(),
    )
    .expect("fixture manifest");
    path
}

fn collect(root: &Path, manifest: &Path, gradle: Option<&Path>) -> Command {
    let mut command = command();
    command
        .arg("collect")
        .arg(manifest)
        .arg(root.join("checkpoints.sqlite"));
    if let Some(gradle) = gradle {
        command.arg("--gradle-root").arg(gradle);
    }
    command.arg("--");
    command
}

#[tokio::test]
async fn schema_and_manifest_failures_are_visible_at_the_cli() {
    let mut schema = command();
    schema.arg("schema");
    let output = run(schema).await;
    assert!(output.status.success());
    let schema: Value = serde_json::from_slice(&output.stdout).expect("schema");
    assert!(schema["extract_result"]["properties"]["observations"].is_object());

    let empty = run(command()).await;
    assert_eq!(empty.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&empty.stderr).contains("usage: rift-collect"));

    let directory = tempfile::tempdir().expect("fixture directory");
    let path = manifest(directory.path(), 1);
    let mut metadata: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("manifest")).expect("JSON");
    metadata["revision"] = json!("invalid");
    std::fs::write(&path, metadata.to_string()).expect("invalid revision fixture");
    let mut invalid = collect(directory.path(), &path, None);
    invalid.arg("unused");
    let result = run(invalid).await;
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("invalid type: string"));
}

#[cfg(unix)]
fn host(
    root: &Path,
    manifest: &Path,
    coverage: &str,
    after_response: &str,
    gradle: Option<&Path>,
) -> Command {
    let mut command = collect(root, manifest, gradle);
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "result": {
            "coverage": coverage,
            "observations": [{
                "id": "fixture", "occurrence": { "start": 0, "end": 3 },
                "enclosing": null, "target": null, "evidence": "syntax"
            }]
        }
    })
    .to_string();
    command.args([
        "sh",
        "-c",
        r#"printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; case "$2" in fail) cat >/dev/null; exit 3;; esac; exec cat >/dev/null"#,
        "fixture",
        &body,
        after_response,
    ]);
    command
}

#[cfg(unix)]
#[tokio::test]
async fn runner_streams_a_batch_and_skips_host_start_on_warm_restart() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let root = directory.path();
    let path = manifest(root, 1);
    let cold = run(host(root, &path, "complete", "", None)).await;
    assert!(cold.status.success(), "{:?}", cold.stderr);
    assert!(String::from_utf8_lossy(&cold.stderr).contains("reused=0 collected=1 partial=0"));
    let batch: Value = serde_json::from_slice(&cold.stdout).expect("batch");
    assert_eq!(batch["batch"]["observations"][0]["id"], "fixture");
    assert_eq!(batch["producer"], "fixture.calls");

    let mut missing = collect(root, &path, None);
    missing.arg(root.join("missing-collector"));
    let warm = run(missing).await;
    assert!(warm.status.success());
    assert_eq!(warm.stdout, cold.stdout);
    assert!(String::from_utf8_lossy(&warm.stderr).contains("reused=1 collected=0 partial=0"));

    std::fs::write(root.join("entry.py"), "g()").expect("edit source");
    let edited = run(host(root, &path, "complete", "", None)).await;
    assert!(edited.status.success());
    assert_ne!(edited.stdout, cold.stdout);
    assert!(String::from_utf8_lossy(&edited.stderr).contains("reused=0 collected=1 partial=0"));
}

#[cfg(unix)]
#[tokio::test]
async fn partial_and_nonzero_host_exit_keep_distinct_status() {
    let directory = tempfile::tempdir().expect("fixture directory");
    let root = directory.path();
    let path = manifest(root, 1);
    let partial = run(host(root, &path, "partial", "", None)).await;
    assert_eq!(partial.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&partial.stderr).contains("reused=0 collected=0 partial=1"));

    let failed = run(host(root, &path, "complete", "fail", None)).await;
    assert_eq!(failed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&failed.stderr).contains("collector exited with"));
}

#[cfg(unix)]
#[tokio::test]
async fn gradle_build_inputs_invalidate_export_while_source_edits_reuse_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("fixture directory");
    let root = directory.path();
    let exports = || {
        std::fs::read_to_string(root.join("exports"))
            .expect("exports")
            .lines()
            .count()
    };
    let path = manifest(root, 1);
    let wrapper = root.join("gradlew");
    std::fs::write(
        &wrapper,
        r#"#!/bin/sh
set -eu
test -s "$RIFT_GRADLE_SOURCES"
printf '%s' "$RIFT_GRADLE_CONTEXT" > context-path
echo export >> exports
cat artifact.json > "$RIFT_GRADLE_CONTEXT"
"#,
    )
    .expect("wrapper script");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))
        .expect("executable wrapper");
    let artifact = root.join("artifact.json");
    std::fs::write(
        &artifact,
        json!({"build_inputs": [wrapper, root.join("build.gradle"), root.join("gradle/libs.versions.toml"), root.join("gradle/wrapper/gradle-wrapper.properties")]}).to_string(),
    )
    .expect("build input report");

    let cold = run(host(root, &path, "complete", "", Some(root))).await;
    assert!(
        cold.status.success(),
        "{}",
        String::from_utf8_lossy(&cold.stderr)
    );
    let report = std::fs::read_to_string(root.join("context-path")).expect("report path");
    assert!(!Path::new(&report).exists());
    let mut missing = collect(root, &path, Some(root));
    missing.arg(root.join("missing-collector"));
    let warm = run(missing).await;
    assert!(warm.status.success());
    assert_eq!(warm.stdout, cold.stdout);

    assert_eq!(exports(), 1);
    std::fs::write(root.join("entry.py"), "g()").expect("source edit");
    let edited = run(host(root, &path, "complete", "", Some(root))).await;
    assert!(edited.status.success());
    assert_ne!(edited.stdout, cold.stdout);
    assert_eq!(exports(), 1);
    let mut previous = edited.stdout;
    for (index, input) in [
        "build.gradle",
        "gradle/libs.versions.toml",
        "gradle/wrapper/gradle-wrapper.properties",
        "gradlew",
    ]
    .iter()
    .enumerate()
    {
        let input = root.join(input);
        std::fs::create_dir_all(input.parent().expect("input parent")).expect("input directory");
        let mut text = std::fs::read_to_string(&input).unwrap_or_default();
        text.push_str("\n# changed\n");
        std::fs::write(input, text).expect("build input edit");
        let changed = run(host(root, &path, "complete", "", Some(root))).await;
        assert!(
            changed.status.success(),
            "{}",
            String::from_utf8_lossy(&changed.stderr)
        );
        assert_ne!(changed.stdout, previous);
        previous = changed.stdout;
        assert_eq!(exports(), index + 2);
    }
    let input = root.join("build.gradle");
    let modified = std::fs::metadata(&input)
        .expect("build input stat")
        .modified()
        .expect("mtime");
    let text = std::fs::read_to_string(&input)
        .expect("build input")
        .replace("changed", "updated");
    std::fs::write(&input, text).expect("same-size edit");
    std::fs::File::options()
        .write(true)
        .open(input)
        .expect("input")
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .expect("restore mtime");
    let changed = run(host(root, &path, "complete", "", Some(root))).await;
    assert!(changed.status.success());
    assert_ne!(changed.stdout, previous);
    assert_eq!(exports(), 6);
}

#[tokio::test]
async fn jvm_cli_uses_separate_checkpoints_for_syntax_and_compiler() {
    let root = tempfile::tempdir().expect("workspace");
    let source = root.path().join("Entry.java");
    let manifest = root.path().join("sources.json");
    let cache = root.path().join("checkpoints.sqlite");
    std::fs::write(&source, "class Entry { int call() { return helper(); } }").expect("source");
    std::fs::write(
        &manifest,
        json!({
            "producer": "fixture.jvm",
            "revision": 1,
            "context": {"compiler": "fixture", "selection": 2},
            "category": "calls",
            "sources": [{"unit": "rift://source?namespace=local&path=Entry.java", "path": "Entry.java", "filename": "Entry.java", "bindings": {
                "unit": "rift://source?namespace=local&path=Entry.java",
                "source": "rift://source?namespace=local&path=Entry.java",
                "provider": "lsp", "provider_revision": 1,
                "producer": {"name": "fixture.jvm", "revision": "1"},
                "owners": [], "declarations": [], "claims": []
            }}]
        })
        .to_string(),
    )
    .expect("manifest");

    let mut syntax = command();
    syntax.arg("static").arg(&manifest).arg(&cache);
    let syntax = run(syntax).await;
    assert!(syntax.status.success(), "{:?}", syntax.stderr);
    let syntax: Value = serde_json::from_slice(&syntax.stdout).expect("syntax batch");
    assert_eq!(syntax["batch"]["observations"][0]["evidence"], "syntax");

    let body =
        json!({"jsonrpc": "2.0", "id": 1, "result": {"coverage": "complete", "observations": []}})
            .to_string();
    let mut compiler = collect(root.path(), &manifest, None);
    compiler.args([
        "sh",
        "-c",
        r#"printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; exec cat >/dev/null"#,
        "fixture",
        &body,
    ]);
    let compiler = run(compiler).await;
    assert!(compiler.status.success(), "{:?}", compiler.stderr);
    let compiler: Value = serde_json::from_slice(&compiler.stdout).expect("compiler batch");
    assert_ne!(compiler["context"], syntax["context"]);
    assert_eq!(compiler["batch"]["coverage"], "complete");
    std::fs::write(&source, "class Entry { int call() { return helper(1); } }")
        .expect("edit source");
    let mut edited = collect(root.path(), &manifest, None);
    edited.args([
        "sh",
        "-c",
        r#"printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; exec cat >/dev/null"#,
        "fixture",
        &body,
    ]);
    let edited = run(edited).await;
    assert!(edited.status.success(), "{:?}", edited.stderr);
    assert!(String::from_utf8_lossy(&edited.stderr).contains("reused=0 collected=1 partial=0"));
    let edited: Value = serde_json::from_slice(&edited.stdout).expect("edited publication");
    assert_ne!(edited["source_identity"], compiler["source_identity"]);
}

#[cfg(unix)]
#[tokio::test]
async fn jvm_cli_publishes_compiler_targets_with_candidate_bindings() {
    let root = tempfile::tempdir().expect("workspace");
    let inventory = super::jvm_bindings::inventory();
    let compilation = super::jvm_bindings::compilation("first");
    let mut batch = super::jvm_bindings::batch(&inventory);
    batch.bindings = Some(compilation.clone());
    let manifest = root.path().join("sources.json");
    for path in ["Client.java", "Parser.kt"] {
        std::fs::write(root.path().join(path), "x".repeat(80)).expect("admitted bytes");
    }
    let identity = rift_core::FileIdentity::Stat(rift_core::FileStat::of(
        &std::fs::metadata(root.path().join("Parser.kt")).expect("target metadata"),
    ));
    batch.observations[0]
        .target
        .as_mut()
        .expect("target")
        .identity = rift_core::FileKey::captured(&root.path().join("Parser.kt"), identity);
    std::fs::write(&manifest, json!({
        "producer": "jvm.compiler", "revision": 1, "context": {"compiler": "fixture", "selection": 2}, "category": "calls",
        "sources": [
            {"unit": compilation.unit, "path": "Client.java", "filename": "Client.java"},
            {"unit": "rift://source?namespace=local&path=Parser.kt", "path": "Parser.kt", "filename": "Parser.kt", "selected": false}
        ]
    }).to_string()).expect("manifest");
    let launch = |batch: &rift_collect::Batch| {
        let body = json!({"jsonrpc": "2.0", "id": 1, "result": batch}).to_string();
        let mut launch = collect(root.path(), &manifest, None);
        launch.args([
            "sh",
            "-c",
            r#"printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; exec cat >/dev/null"#,
            "fixture",
            &body,
        ]);
        launch
    };
    let result = run(launch(&batch)).await;
    assert!(result.status.success(), "{:?}", result.stderr);
    let output: Value = serde_json::from_slice(&result.stdout).expect("publication");
    assert_eq!(output["batch"]["coverage"], "complete");
    assert_eq!(
        output["batch"]["occurrences"][0]["target"]["candidate"]["binding"]["jpms.module"],
        "first"
    );
    assert_eq!(
        output["batch"]["occurrences"][0]["target"]["scope"],
        "rift://source?namespace=local&path=Parser.kt#10-30"
    );
    let mut warm = collect(root.path(), &manifest, None);
    warm.arg(root.path().join("unused-worker"));
    let warm = run(warm).await;
    assert!(warm.status.success(), "{:?}", warm.stderr);
    assert_eq!(warm.stdout, result.stdout);

    let mut metadata: Value =
        serde_json::from_slice(&std::fs::read(&manifest).expect("manifest bytes"))
            .expect("metadata");
    let selected = batch.bindings.as_mut().expect("emitted bindings");
    let declarations = std::mem::take(&mut selected.declarations);
    selected.provider_revision = 4;
    metadata["context"]["selection"] = json!(4);
    std::fs::write(&manifest, metadata.to_string()).expect("changed resolver selection");
    let unresolved = run(launch(&batch)).await;
    assert!(unresolved.status.success(), "{:?}", unresolved.stderr);
    assert!(String::from_utf8_lossy(&unresolved.stderr).contains("reused=0 collected=1 partial=0"));
    let output: Value = serde_json::from_slice(&unresolved.stdout).expect("unresolved publication");
    assert_eq!(output["batch"]["unresolved"][0]["id"], "call-1");

    let selected = batch.bindings.as_mut().expect("emitted bindings");
    selected.declarations = declarations;
    selected.provider_revision = 5;
    metadata["context"]["selection"] = json!(5);
    std::fs::write(&manifest, metadata.to_string()).expect("resolved selection");
    let resolved = run(launch(&batch)).await;
    assert!(resolved.status.success(), "{:?}", resolved.stderr);
    assert!(String::from_utf8_lossy(&resolved.stderr).contains("reused=0 collected=1 partial=0"));
    let output: Value = serde_json::from_slice(&resolved.stdout).expect("resolved publication");
    assert_eq!(output["batch"]["occurrences"][0]["provider_revision"], 5);
}
