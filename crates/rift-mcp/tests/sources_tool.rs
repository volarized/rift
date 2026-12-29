//! The `sources` tool through a served workspace: a whole file, a byte range, a commit by
//! context and by address, a nested path, and a package release read from the global fixture:
//! whole, in pieces, and while the endpoint does not answer.

use std::time::Duration;

use crate::global_api::{self, FixtureOptions, GlobalFixture, Hold, SymbolFixture};
use crate::workspace_client::{
    ServedWorkspace, TestResult, failed_call, served_prepared_workspace, tool_request,
};
use rift_history::fixture::printed_folder;
#[cfg(unix)]
use rift_protocol::error::{ErrorCode, RetryDirective};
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

fn git(root: &std::path::Path, revision: &str) -> TestResult<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", revision])
        .current_dir(root)
        .output()?;
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

async fn served(configuration: Option<String>) -> TestResult<ServedWorkspace> {
    served_prepared(configuration, |_| {}).await
}

/// The workspace of [`served`], with `prepare` run over its folder before the server starts.
async fn served_prepared(
    configuration: Option<String>,
    prepare: impl FnOnce(&std::path::Path),
) -> TestResult<ServedWorkspace> {
    served_prepared_workspace(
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
            ("src/a.rs", "pub mod b;\n"),
            ("src/a/b.rs", "pub mod c;\n"),
            (NESTED_PATH, NESTED),
        ],
        configuration,
        prepare,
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
        json!({"value": "worktree=.", "worktree": printed_folder(directory.path())})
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
    let (past, text) = read(&client, json!({"source": file, "page": 9})).await?;
    assert_eq!(
        past["sources"],
        json!([{"source": file, "path": "src/lib.rs", "text": "", "page": 9, "pages": 1}])
    );
    assert_eq!(text, format!("{file} | page 9/1\n{context}\n"));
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

    let worktree = printed_folder(root);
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

/// `staged=true` reads what `git add` recorded, not the file on disk, and its address reads the
/// same text again. A file in conflict has no staged version, which its entry says.
#[tokio::test]
async fn a_staged_context_reads_the_staged_text_and_names_a_file_in_conflict() -> TestResult {
    use rift_history::fixture::{self, commit_all, init, merge_conflict};

    let (directory, client, server_task) = served_prepared(None, |root| {
        let write = |path: &str, text: &str| {
            std::fs::write(root.join(path), text).expect("a fixture file is written");
        };
        init(root);
        commit_all(root, "first");
        fixture::git(root, &["checkout", "-q", "-b", "other"]);
        write(NESTED_PATH, "pub fn theirs() {}\n");
        commit_all(root, "theirs");
        fixture::git(root, &["checkout", "-q", "main"]);
        write(NESTED_PATH, "pub fn ours() {}\n");
        commit_all(root, "ours");
        merge_conflict(root, "other");
        write("src/lib.rs", "pub mod a;\npub fn staged() {}\n");
        fixture::git(root, &["add", "src/lib.rs"]);
        write("src/lib.rs", "pub mod a;\npub fn live() {}\n");
    })
    .await?;
    let file = "rift://source?namespace=local&path=src/lib.rs";
    let staged = "rift://source?namespace=local&cached=true&path=src/lib.rs";
    let head = git(directory.path(), "HEAD")?;
    let pinned = format!("rift://source?namespace=local&revision={head}&path=src/lib.rs");

    let (live, _) = read(&client, json!({"source": file})).await?;
    assert_eq!(live["sources"][0]["text"], "pub mod a;\npub fn live() {}");

    let (answer, text) = read(
        &client,
        json!({"source": [file, pinned], "context": "staged=true"}),
    )
    .await?;
    assert_eq!(answer["context"]["value"], "worktree=.&staged=true");
    let read_staged = json!({"source": staged, "path": "src/lib.rs", "first_line": 1,
        "last_line": 2, "text": "pub mod a;\npub fn staged() {}", "page": 1, "pages": 1});
    assert_eq!(answer["sources"][0], read_staged);
    // An address that names a commit reads it under any context.
    assert_eq!(answer["sources"][1]["source"], pinned);
    assert_eq!(answer["sources"][1]["text"], LIB.trim_end());
    assert!(
        text.starts_with(&format!(
            "{staged} | lines 1-2 | page 1/1\ncontext: worktree=.&staged=true (main worktree)\n"
        )),
        "{text}"
    );
    let (by_address, _) = read(&client, json!({"source": staged})).await?;
    assert_eq!(by_address["sources"], json!([read_staged]));

    let nested = format!("rift://source?namespace=local&path={NESTED_PATH}");
    let refusal = format!("source is in conflict and has no staged version: {NESTED_PATH}");
    let failure = failed_call(
        client
            .call_tool(tool_request(
                "sources",
                &json!({"source": nested, "context": "staged=true"}),
            ))
            .await,
    )?;
    assert_eq!(
        failure.code,
        rift_protocol::error::ErrorCode::ContentUnavailable
    );
    assert!(failure.message.contains(&refusal), "{}", failure.text);
    let (listed, _) = read(
        &client,
        json!({"source": [nested, file], "context": "staged=true"}),
    )
    .await?;
    assert_eq!(listed["sources"][0]["code"], "content_unavailable");
    assert!(
        listed["sources"][0]["message"]
            .as_str()
            .is_some_and(|message| message.contains(&refusal)),
        "{listed}"
    );
    assert_eq!(listed["sources"][1], read_staged);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// The file of the package release the global fixture holds.
const RELEASE: &str =
    "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs";

/// A workspace that depends on the package of [`RELEASE`], served with `fixture` as its global
/// index.
async fn served_with_release(fixture: &GlobalFixture) -> TestResult<ServedWorkspace> {
    served_with_settings(fixture, "", "1m").await
}

async fn served_with_settings(
    fixture: &GlobalFixture,
    settings: &str,
    request: &str,
) -> TestResult<ServedWorkspace> {
    served(Some(format!(
        "{settings}[global]\nenabled = true\nendpoint = \"{}\"\nattempts = 1\ntimeouts.request = \"{request}\"\n\n[[dependencies.packages]]\nmanager = \"cargo\"\nregistry = \"crates.io\"\nname = \"demo\"\nversion = \"1.0.0\"\n",
        fixture.endpoint,
    )))
    .await
}

/// The byte ranges of [`RELEASE`] that `fixture` was asked for, in order; an empty text stands
/// for the whole file.
async fn requested_ranges(fixture: &GlobalFixture) -> Vec<String> {
    fixture
        .requests()
        .await
        .into_iter()
        .filter(|request| request.uri.ends_with("/sources"))
        .filter_map(|request| request.body?["uri"].as_str().map(str::to_owned))
        .map(|uri| {
            uri.split_once('#')
                .map_or_else(String::new, |(_, range)| range.to_owned())
        })
        .collect()
}

/// A range over the 1 MiB of one read arrives in pieces, and so do the bytes before a range,
/// which give its first line. A piece may end inside a character.
#[tokio::test]
async fn a_global_range_over_one_read_arrives_in_pieces() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        large_source: true,
        ..FixtureOptions::default()
    })
    .await?;
    let (_directory, client, server_task) = served_with_release(&fixture).await?;
    let line = global_api::large_source_line();
    let width = line.len();
    let (first, last) = (width, width * 5001);
    let read_max = usize::try_from(rift_protocol::read::SOURCE_READ_BYTES_MAX)?;

    let long = format!("{RELEASE}#{first}-{last}");
    let (answer, _) = read(&client, json!({"source": long, "max_results": 10000})).await?;
    let source = &answer["sources"][0];
    assert_eq!(source["source"], long);
    assert_eq!(
        (
            &source["first_line"],
            &source["last_line"],
            &source["pages"]
        ),
        (&json!(2), &json!(5001), &json!(1))
    );
    let expected = line.repeat(5000);
    assert!(
        source["text"].as_str() == expected.strip_suffix('\n'),
        "the text must equal the range of the source"
    );
    assert_eq!(
        requested_ranges(&fixture).await,
        [
            format!("0-{first}"),
            format!("{first}-{}", first + read_max),
            format!("{}-{last}", first + read_max),
        ]
    );

    let late = format!("{RELEASE}#{}-{last}", last - width);
    let (answer, _) = read(&client, json!({"source": late})).await?;
    let source = &answer["sources"][0];
    assert_eq!(
        (&source["first_line"], &source["last_line"]),
        (&json!(5001), &json!(5001))
    );
    assert_eq!(source["text"].as_str(), line.strip_suffix('\n'));
    assert_eq!(
        requested_ranges(&fixture).await[3..],
        [
            format!("0-{read_max}"),
            format!("{read_max}-{}", last - width),
            format!("{}-{last}", last - width),
        ]
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A whole global file over the bound of one read asks for a byte range.
#[tokio::test]
async fn a_whole_global_file_over_one_read_asks_for_a_range() -> TestResult {
    let fixture = GlobalFixture::start_with(FixtureOptions {
        large_source: true,
        ..FixtureOptions::default()
    })
    .await?;
    let (_directory, client, server_task) = served_with_release(&fixture).await?;
    let failure = failed_call(
        client
            .call_tool(tool_request("sources", &json!({"source": RELEASE})))
            .await,
    )?;
    assert_eq!(
        failure.code,
        rift_protocol::error::ErrorCode::InvalidRequest
    );
    assert_eq!(failure.retry, rift_protocol::error::RetryDirective::Never);
    assert!(
        failure
            .message
            .contains("the source is larger than one read; name a byte range"),
        "{}",
        failure.text
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// How long the fixture holds each source answer: past the end of the test.
const HELD: Duration = Duration::from_mins(10);

/// When the global request ends before the tool deadline, the local files still answer.
#[tokio::test]
async fn a_silent_endpoint_leaves_the_local_addresses_answered() -> TestResult {
    let fixture =
        GlobalFixture::start_holding(SymbolFixture::Valid, Some(Hold::Read(HELD))).await?;
    let (_directory, client, server_task) = served_with_settings(&fixture, "", "1s").await?;
    let file = "rift://source?namespace=local&path=src/lib.rs";
    let nested = format!("rift://source?namespace=local&path={NESTED_PATH}");
    let global = ["", "#0-10", "#0-11", "#0-12"].map(|range| format!("{RELEASE}{range}"));
    let started = tokio::time::Instant::now();
    let (answer, _) = read(
        &client,
        json!({"source": [global[0], file, global[1], global[2], nested, global[3]]}),
    )
    .await?;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "one deadline bounds the call"
    );
    let sources = answer["sources"].as_array().ok_or("sources")?;
    assert_eq!(sources.len(), 6, "{answer}");
    assert_eq!(sources[1]["source"], file);
    assert_eq!(sources[1]["text"], LIB.trim_end());
    assert_eq!(sources[4]["source"], nested);
    assert_eq!(sources[4]["text"], NESTED.trim_end());
    for (index, address) in [0, 2, 3, 5].into_iter().zip(&global) {
        let source = &sources[index];
        assert_eq!(source["source"], *address);
        assert_eq!(source["code"], "temporarily_unavailable", "{answer}");
        assert!(
            source["message"]
                .as_str()
                .is_some_and(|message| message.contains("deadline")),
            "{answer}"
        );
    }
    assert_eq!(
        requested_ranges(&fixture).await.first().map(String::as_str),
        Some(""),
        "the endpoint received the first global read"
    );
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A silent endpoint spends the time of the whole call. No later range starts.
#[tokio::test]
async fn a_silent_endpoint_ends_the_sources_call_at_its_deadline() -> TestResult {
    let fixture =
        GlobalFixture::start_holding(SymbolFixture::Valid, Some(Hold::Read(HELD))).await?;
    let (_directory, client, server_task) =
        served_with_settings(&fixture, "[server.timeouts]\nsources = '500ms'\n", "1m").await?;
    let file = "rift://source?namespace=local&path=src/lib.rs";
    let nested = format!("rift://source?namespace=local&path={NESTED_PATH}");
    let global = ["", "#0-10", "#0-11", "#0-12"].map(|range| format!("{RELEASE}{range}"));
    let started = tokio::time::Instant::now();
    let request = tool_request(
        "sources",
        &json!({"source": [global[0], file, global[1], global[2], nested, global[3]]}),
    );
    let failure = failed_call(client.call_tool(request).await)?;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "one deadline bounds the call"
    );
    assert_eq!(
        failure.code,
        rift_protocol::error::ErrorCode::TemporarilyUnavailable
    );
    assert!(
        failure.text.contains("server.timeouts.sources") && failure.text.contains("500ms"),
        "{failure:?}"
    );
    assert_eq!(requested_ranges(&fixture).await, [""]);
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

/// A list whose addresses all fail is an answer, as a list of missing symbols is for `symbols`.
#[tokio::test]
async fn a_list_of_failing_addresses_is_an_answer_for_sources_and_symbols() -> TestResult {
    let (_directory, client, server_task) = served(None).await?;
    let missing = ["a.rs", "b.rs"].map(|path| format!("rift://source?namespace=local&path={path}"));
    let (answer, _) = read(&client, json!({"source": missing})).await?;
    let sources = answer["sources"].as_array().ok_or("sources")?;
    assert_eq!(sources.len(), 2, "{answer}");
    for (source, address) in sources.iter().zip(&missing) {
        assert_eq!(source["source"], *address);
        assert_eq!(source["code"], "resource_not_found", "{answer}");
    }
    let symbols = client
        .call_tool(tool_request(
            "symbols",
            &json!({"symbol": ["rift://symbol/rust/probe#gone", "rift://symbol/rust/probe#lost"]}),
        ))
        .await?;
    assert_eq!(symbols.is_error, Some(false), "{symbols:?}");
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_path_that_is_no_served_file_answers_with_its_reason() -> TestResult {
    let (_directory, client, server_task) = served_prepared(None, |root| {
        std::fs::write(root.join(".gitignore"), "secret.txt\n").expect("ignore file");
        std::fs::write(root.join("secret.txt"), "x\n").expect("ignored file");
        #[cfg(unix)]
        std::os::unix::fs::symlink("gone", root.join("dangling")).expect("link");
    })
    .await?;
    let paths = [
        "secret.txt",
        "src",
        "target/x",
        "target/a%E2%80%A8b%E2%80%AEc",
    ];
    let addresses = paths.map(|path| format!("rift://source?namespace=local&path={path}"));
    let (answer, text) = read(&client, json!({"source": addresses})).await?;
    for (index, reason) in [
        "secret.txt cannot be read: Git ignores it",
        "src cannot be read: it is a folder",
        "target/x cannot be read: Rift reads no file or folder named `target`",
        "target/a\\u{2028}b\\u{202e}c cannot be read: Rift reads no file or folder",
    ]
    .into_iter()
    .enumerate()
    {
        let entry = &answer["sources"][index];
        assert_eq!(entry["code"], "content_unavailable", "{answer}");
        let message = entry["message"].as_str().ok_or("message")?;
        assert!(message.starts_with(reason), "{message}");
        assert!(text.contains(message), "{text}");
    }
    #[cfg(unix)]
    {
        let dangling = failed_call(
            client
                .call_tool(tool_request(
                    "sources",
                    &json!({"source": "rift://source?namespace=local&path=dangling"}),
                ))
                .await,
        )?;
        assert_eq!(dangling.code, ErrorCode::StorageFailure, "{dangling:?}");
        assert_eq!(dangling.retry, RetryDirective::SameRequest, "{dangling:?}");
    }
    let single = failed_call(
        client
            .call_tool(tool_request("sources", &json!({"source": addresses[0]})))
            .await,
    )?;
    assert!(single.message.contains("Git ignores it"), "{single:?}");
    client.cancel().await?;
    server_task.await?;
    Ok(())
}

#[tokio::test]
async fn a_package_release_reads_from_the_global_fixture() -> TestResult {
    let fixture = GlobalFixture::start(SymbolFixture::Valid).await?;
    let (directory, client, server_task) = served_with_release(&fixture).await?;
    let release = RELEASE;
    let (answer, text) = read(&client, json!({"source": release})).await?;
    assert_eq!(
        answer["context"],
        json!({"value": "worktree=.", "worktree": printed_folder(directory.path())})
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
