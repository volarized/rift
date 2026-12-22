//! The `sources` tool through a served workspace: a whole file, a byte range, a commit by
//! context and by address, a nested path, and a package release read from the global fixture.

use crate::global_api::{GlobalFixture, SymbolFixture};
use crate::workspace_client::{ServedWorkspace, TestResult, served_workspace, tool_request};
use rmcp::service::RunningService;
use serde_json::{Value, json};

type Client = RunningService<rmcp::RoleClient, ()>;

const LIB: &str = "pub mod a;\npub fn lib() {}\n";
const NESTED_PATH: &str = "src/a/b/c.rs";
const NESTED: &str = "pub fn deep() {}\npub fn deeper() {}\n";

/// One `sources` call: the structured answer and the text block.
async fn read(client: &Client, arguments: Value) -> TestResult<(Value, String)> {
    let answer = client
        .call_tool(tool_request("sources", &arguments))
        .await?;
    assert_eq!(answer.is_error, Some(false), "{answer:?}");
    let text = answer
        .content
        .iter()
        .find_map(|block| block.as_text().map(|text| text.text.clone()))
        .ok_or("text block")?;
    let structured = answer.structured_content.ok_or("structured answer")?;
    Ok((structured, text))
}

fn canonical(path: &std::path::Path) -> TestResult<String> {
    Ok(path.canonicalize()?.to_string_lossy().into_owned())
}

fn git(root: &std::path::Path, revision: &str) -> TestResult<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", revision])
        .current_dir(root)
        .output()?;
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

async fn served(configuration: Option<String>) -> TestResult<ServedWorkspace> {
    served_workspace(
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", LIB),
            (NESTED_PATH, NESTED),
        ],
        configuration,
    )
    .await
}

#[tokio::test]
async fn a_file_a_range_and_a_nested_path_read_as_lines() -> TestResult {
    let (directory, client, server_task) = served(None).await?;
    let file = "rift://source?namespace=local&path=src/lib.rs";
    // Bytes 11..26 hold the second line of the file.
    let range = "rift://source?namespace=local&path=src/lib.rs#11-26";
    let nested = format!("rift://source?namespace=local&path={NESTED_PATH}");
    let (answer, text) = read(&client, json!({"source": [file, range, nested]})).await?;
    let sources = answer["sources"].as_array().ok_or("sources")?;
    assert_eq!(sources.len(), 3, "{answer}");
    assert_eq!(sources[0]["source"], file);
    assert_eq!(sources[0]["path"], "src/lib.rs");
    assert_eq!(sources[0]["first_line"], 1);
    assert_eq!(sources[0]["last_line"], 2);
    assert_eq!(sources[0]["text"], "pub mod a;\npub fn lib() {}");
    assert_eq!(sources[1]["source"], range);
    assert_eq!(sources[1]["path"], "src/lib.rs");
    assert_eq!(sources[1]["first_line"], 2);
    assert_eq!(sources[1]["last_line"], 2);
    assert_eq!(sources[1]["text"], "pub fn lib() {}");
    assert_eq!(sources[2]["source"], nested);
    assert_eq!(sources[2]["path"], NESTED_PATH);
    assert_eq!(sources[2]["first_line"], 1);
    assert_eq!(sources[2]["last_line"], 2);
    assert_eq!(sources[2]["text"], "pub fn deep() {}\npub fn deeper() {}");
    for source in sources {
        assert_eq!((&source["page"], &source["pages"]), (&json!(1), &json!(1)));
    }
    assert_eq!(
        answer["context"],
        json!({"value": "worktree=.", "worktree": canonical(directory.path())?})
    );
    let context = "context: worktree=. (main worktree)";
    assert_eq!(
        text,
        format!(
            "{file} | lines 1-2 | page 1/1\n{context}\n\npub mod a;\npub fn lib() {{}}\n\n\
             {range} | lines 2-2 | page 1/1\n{context}\n\npub fn lib() {{}}\n\n\
             {nested} | lines 1-2 | page 1/1\n{context}\n\npub fn deep() {{}}\npub fn deeper() {{}}\n"
        )
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_commit_reads_by_context_and_by_address() -> TestResult {
    use rift_history::fixture::{commit_all, init};

    let (directory, client, server_task) = served(None).await?;
    let root = directory.path();
    init(root);
    commit_all(root, "first");
    std::fs::write(root.join("src/lib.rs"), "pub mod a;\npub fn changed() {}\n")?;
    commit_all(root, "second");
    let first = git(root, "HEAD~1")?;
    let first = first.as_str();
    let file = "rift://source?namespace=local&path=src/lib.rs";

    let worktree = canonical(root)?;
    let head_commit = git(root, "HEAD")?;
    let main = json!({
        "value": "worktree=.",
        "worktree": worktree,
        "branch": "main",
        "head": head_commit,
    });
    let pinned = format!("rift://source?namespace=local&revision={first}&path=src/lib.rs");

    let (head, text) = read(&client, json!({"source": file})).await?;
    assert_eq!(head["context"], main);
    assert_eq!(
        head["sources"],
        json!([{"source": file, "path": "src/lib.rs", "first_line": 1, "last_line": 2,
                "text": "pub mod a;\npub fn changed() {}", "page": 1, "pages": 1}])
    );
    assert_eq!(
        text,
        format!(
            "{file} | lines 1-2 | page 1/1\ncontext: worktree=. (main worktree)\n\npub mod a;\npub fn changed() {{}}\n"
        )
    );

    let (earlier, text) = read(
        &client,
        json!({"source": file, "context": "revision=HEAD~1"}),
    )
    .await?;
    assert_eq!(
        earlier["context"],
        json!({"value": "worktree=.&revision=HEAD~1", "worktree": worktree, "commit": first})
    );
    assert_eq!(
        earlier["sources"],
        json!([{"source": pinned, "path": "src/lib.rs", "first_line": 1, "last_line": 2,
                "text": "pub mod a;\npub fn lib() {}", "page": 1, "pages": 1}])
    );
    assert_eq!(
        text,
        format!(
            "{pinned} | lines 1-2 | page 1/1\ncontext: worktree=.&revision=HEAD~1 (main worktree)\n\npub mod a;\npub fn lib() {{}}\n"
        )
    );

    let (by_address, text) = read(&client, json!({"source": pinned})).await?;
    assert_eq!(by_address["context"], main);
    assert_eq!(by_address["sources"], earlier["sources"]);
    assert_eq!(
        text,
        format!(
            "{pinned} | lines 1-2 | page 1/1\ncontext: worktree=. (main worktree)\n\npub mod a;\npub fn lib() {{}}\n"
        )
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_package_release_reads_from_the_global_fixture() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let configuration = format!(
        "[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\n\n[[dependencies.packages]]\nmanager = \"cargo\"\nregistry = \"crates.io\"\nname = \"demo\"\nversion = \"1.0.0\"\n",
        fixture.endpoint,
    );
    let (directory, client, server_task) = served(Some(configuration)).await?;
    let release = "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs";
    let (answer, text) = read(&client, json!({"source": release})).await?;
    assert_eq!(
        answer["context"],
        json!({"value": "worktree=.", "worktree": canonical(directory.path())?})
    );
    assert_eq!(
        answer["sources"],
        json!([{"source": release, "path": "src/lib.rs", "first_line": 1, "last_line": 2,
                "text": "pub fn helper_beacon() {}\npub fn beacon() {}", "page": 1, "pages": 1}])
    );
    assert_eq!(
        text,
        format!(
            "{release} | lines 1-2 | page 1/1\ncontext: worktree=. (main worktree)\n\npub fn helper_beacon() {{}}\npub fn beacon() {{}}\n"
        )
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}
