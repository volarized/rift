//! Default reads use the folder where the real proxy starts (#2035).

use std::fs;

use rmcp::model::ReadResourceRequestParams;
use serde_json::json;

use super::{fixture_git, repository_linked_workspaces};
use crate::harness::{
    StopOnDrop, TestResult, assigned_port_key, laid_out_workspace, proxied_call, proxy_client,
    resource_json, within,
};

/// A resource without context reads the linked checkout that started `rift mcp`.
#[tokio::test]
async fn a_linked_proxy_map_reads_its_starting_folder() -> TestResult {
    let main = laid_out_workspace(
        &[
            ("lib.rs", "pub fn amber() {}\n"),
            ("Cargo.toml", "[workspace]\n"),
        ],
        &assigned_port_key()?,
    )?;
    let (_parent, roots) = repository_linked_workspaces(main.path(), &["amber", "cedar"])?;
    let linked = &roots[1];
    fs::write(linked.join("linked.md"), "# Linked checkout\n")?;
    let _stop = StopOnDrop::new(main.path());
    let client = proxy_client(linked).await?;
    let response = within(
        "linked map",
        client.read_resource(ReadResourceRequestParams::new("rift://map")),
    )
    .await??;
    let map: rift_protocol::map::WorkspaceMap =
        serde_json::from_value(resource_json(&response, "rift://map")?)?;
    assert!(map.docs.iter().any(|path| path.0 == "linked.md"), "{map:?}");
    client.cancel().await?;
    Ok(())
}

/// The same proxy keeps its default root after its working folder is replaced.
/// Unix permits removing the current directory of a running process.
#[cfg(unix)]
#[tokio::test]
async fn a_linked_proxy_map_reads_its_recreated_folder() -> TestResult {
    use crate::harness::{require_success, run_rift};

    let main = laid_out_workspace(
        &[
            ("lib.rs", "pub fn amber() {}\n"),
            ("Cargo.toml", "[workspace]\n"),
        ],
        &assigned_port_key()?,
    )?;
    let (_parent, roots) = repository_linked_workspaces(main.path(), &["amber", "cedar"])?;
    let linked = &roots[1];
    let written = linked.to_str().ok_or("worktree path must be UTF-8")?;
    let _stop = StopOnDrop::new(main.path());
    let client = proxy_client(linked).await?;
    within("initial tool listing", client.list_all_tools()).await??;
    // Release the served workspace before replacing its directory. The proxy stays alive
    // while the server reconnects to the same canonical root.
    let stopped = run_rift(main.path(), &["server", "stop"]).await?;
    require_success(&stopped, "stop before replacing the worktree")?;
    fixture_git(main.path(), &["worktree", "remove", "--force", written])?;
    fixture_git(
        main.path(),
        &["worktree", "add", "-q", "--detach", written, "HEAD"],
    )?;
    fs::write(linked.join("recreated.md"), "# Recreated checkout\n")?;
    let response = within(
        "recreated map",
        client.read_resource(ReadResourceRequestParams::new("rift://map")),
    )
    .await??;
    let map: rift_protocol::map::WorkspaceMap =
        serde_json::from_value(resource_json(&response, "rift://map")?)?;
    assert!(
        map.docs.iter().any(|path| path.0 == "recreated.md"),
        "{map:?}"
    );
    client.cancel().await?;
    Ok(())
}

/// A real proxy can open its repository after its starting worktree disappears (#2035).
/// Unix permits removing the current directory of a running process.
#[cfg(unix)]
#[tokio::test]
async fn a_linked_proxy_reads_contexts_after_removal_and_recreation() -> TestResult {
    use crate::harness::{proxied_result, tool_failure};

    let main_source = "function beacon() { return 11; }";
    let main = laid_out_workspace(
        &[
            ("lib.rs", "pub fn amber() {}\n"),
            ("Cargo.toml", "[workspace]\n"),
        ],
        &assigned_port_key()?,
    )?;
    let (_parent, roots) = repository_linked_workspaces(main.path(), &["amber", "cedar"])?;
    let linked = &roots[1];
    let written = linked.to_str().ok_or("worktree path must be UTF-8")?;
    let name = linked
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or("worktree name")?;
    fs::write(main.path().join("lib.mjs"), format!("export {main_source}"))?;
    fixture_git(main.path(), &["add", "lib.mjs"])?;
    fixture_git(
        main.path(),
        &["-c", "commit.gpgsign=false", "commit", "-qm", "add symbol"],
    )?;
    fixture_git(main.path(), &["branch", "-M", "main"])?;
    let _stop = StopOnDrop::new(main.path());
    let client = proxy_client(linked).await?;
    let mut request = json!({
        "symbol": "rift://symbol/javascript/lib#beacon", "include": ["preview"],
        "context": "worktree=.",
    });
    let answer = proxied_call(&client, "symbols", &request).await?;
    assert_eq!(answer["sources"][0]["preview"], main_source, "{answer}");
    fixture_git(main.path(), &["worktree", "remove", "--force", written])?;
    for context in ["worktree=.", "revision=main"] {
        request["context"] = json!(context);
        let answer = proxied_call(&client, "symbols", &request).await?;
        assert_eq!(answer["sources"][0]["preview"], main_source, "{answer}");
    }
    let _ = request
        .as_object_mut()
        .ok_or("symbol request")?
        .remove("context");
    let refused = proxied_result(&client, "symbols", &request).await?;
    let refusal = tool_failure(&refused)?;
    let missing = format!("There is no worktree {name} in this repository.");
    assert!(refusal.text.contains(&missing), "{}", refusal.text);
    assert!(
        refusal.text.contains("Available worktrees are:"),
        "{}",
        refusal.text
    );
    assert!(
        refusal.text.contains("context: worktree=."),
        "{}",
        refusal.text
    );
    fixture_git(
        main.path(),
        &["worktree", "add", "-q", "--detach", written, "main"],
    )?;
    request["context"] = json!("worktree=.");
    let answer = proxied_call(&client, "symbols", &request).await?;
    assert_eq!(answer["sources"][0]["preview"], main_source, "{answer}");
    client.cancel().await?;
    Ok(())
}

/// With one checkout, an unaddressed symbol reads the subfolder that started the proxy.
#[tokio::test]
async fn a_subfolder_proxy_reads_symbols_without_context() -> TestResult {
    let source = "function beacon() { return 22; }";
    let main = laid_out_workspace(
        &[
            ("lib.mjs", "export function beacon() { return 11; }\n"),
            ("docs/lib.mjs", &format!("export {source}")),
        ],
        &assigned_port_key()?,
    )?;
    let docs = main.path().join("docs");
    fs::copy(main.path().join("rift.toml"), docs.join("rift.toml"))?;
    fixture_git(main.path(), &["init", "-q"])?;
    fixture_git(main.path(), &["add", "."])?;
    fixture_git(
        main.path(),
        &["-c", "commit.gpgsign=false", "commit", "-qm", "add sources"],
    )?;
    let _stop = StopOnDrop::new(main.path());
    let client = proxy_client(&docs).await?;
    let request = json!({
        "symbol": "rift://symbol/javascript/lib#beacon", "include": ["preview"],
    });
    let answer = proxied_call(&client, "symbols", &request).await?;
    assert_eq!(answer["sources"][0]["preview"], source, "{answer}");
    client.cancel().await?;
    Ok(())
}
