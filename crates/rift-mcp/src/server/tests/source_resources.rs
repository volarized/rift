use rmcp::ServiceExt as _;
use rmcp::model::{ErrorCode, ReadResourceRequestParams, ResourceContents};

use super::{TestResult, unsupervised_server};

#[tokio::test]
async fn profile_source_access_uses_its_root_file_settings() -> TestResult {
    let directory = tempfile::tempdir()?;
    let profile = directory.path().join("docs");
    std::fs::create_dir(&profile)?;
    std::fs::write(profile.join("file"), "profile bytes")?;
    std::fs::write(
        directory.path().join("rift.toml"),
        "[profiles.docs]\nroot = 'docs'\n[profiles.docs.source]\nexclude = ['file']\n",
    )?;
    let harness = unsupervised_server(&profile).await?;
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (client, server) = tokio::join!(().serve(a), harness.server.clone().serve(b));
    let client = client?;
    let server = server?;
    let error = client
        .read_resource(ReadResourceRequestParams::new(
            "rift://source?namespace=local&path=file",
        ))
        .await
        .expect_err("profile exclusion");
    let rmcp::ServiceError::McpError(error) = error else {
        return Err("MCP resource error".into());
    };
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn local_resources_read_original_slices_and_refuse_unavailable_bytes() -> TestResult {
    let directory = tempfile::tempdir()?;
    std::fs::write(
        directory.path().join("file"),
        b"\xef\xbb\xbf\xc3\xa9\r\n\xff",
    )?;
    let harness = unsupervised_server(directory.path()).await?;
    assert_eq!(harness.server.source_root, directory.path().canonicalize()?);
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (client, server) = tokio::join!(().serve(a), harness.server.clone().serve(b));
    let client = client?;
    let server = server?;
    for (fragment, expected, is_text) in [
        ("#3-5", &b"\xc3\xa9"[..], true),
        ("#4-5", &b"\xa9"[..], false),
        ("#5-7", &b"\r\n"[..], true),
        ("#8-8", &b""[..], true),
    ] {
        let uri = format!("rift://source?namespace=local&path=file{fragment}");
        let answer = client
            .read_resource(ReadResourceRequestParams::new(uri))
            .await?;
        let (resolved, bytes, text) = match &answer.contents[..] {
            [ResourceContents::TextResourceContents { uri, text, .. }] => {
                (uri, text.as_bytes().to_vec(), true)
            }
            [ResourceContents::BlobResourceContents { uri, blob, .. }] => {
                (uri, data_encoding::BASE64.decode(blob.as_bytes())?, false)
            }
            _ => return Err("one source resource content".into()),
        };
        assert_eq!(bytes, expected);
        assert_eq!(text, is_text);
        assert!(
            rift_protocol::identity::SourceAddress::parse(resolved)?
                .selector("worktree")
                .is_none()
        );
    }
    for uri in [
        "rift://source?namespace=local&path=file#0-9",
        "rift://source?namespace=local&path=missing",
        "rift://source?namespace=local&key=builtin",
        "rift://source?namespace=local&cached=true&path=file",
    ] {
        let error = client
            .read_resource(ReadResourceRequestParams::new(uri))
            .await
            .expect_err("resource error");
        let rmcp::ServiceError::McpError(error) = error else {
            return Err("MCP resource error".into());
        };
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    }
    std::fs::write(
        directory.path().join("rift.toml"),
        "[source]\nexclude = ['file']\n",
    )?;
    assert!(
        client
            .read_resource(ReadResourceRequestParams::new(
                "rift://source?namespace=local&path=file"
            ))
            .await
            .is_err()
    );
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn selected_git_resources_pin_commits_and_never_read_saved_replacements() -> TestResult {
    use rift_history::fixture::{commit_all, git, init};
    use rift_protocol::identity::SourceAddress;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    std::fs::write(root.join("file"), "committed\r\n")?;
    commit_all(root, "initial bytes");
    let server =
        super::RiftMcp::build_settled(root, super::WorkspaceIndexLimits::default()).await?;
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (client, server) = tokio::join!(().serve(a), server.serve(b));
    let client = client?;
    let server = server?;
    std::fs::write(root.join("file"), "staged\r\n")?;
    git(root, &["add", "file"]);
    std::fs::write(root.join("file"), b"\xff\0")?;
    let mut pinned = None;
    for (selector, expected) in [
        ("", &b"\xff\0"[..]),
        ("&cached=true", b"staged\r\n"),
        ("&revision=main", b"committed\r\n"),
    ] {
        let answer = client
            .read_resource(ReadResourceRequestParams::new(format!(
                "rift://source?namespace=local{selector}&path=file"
            )))
            .await?;
        let (uri, bytes) = match &answer.contents[..] {
            [ResourceContents::TextResourceContents { uri, text, .. }] => {
                (uri, text.as_bytes().to_vec())
            }
            [ResourceContents::BlobResourceContents { uri, blob, .. }] => {
                (uri, data_encoding::BASE64.decode(blob.as_bytes())?)
            }
            _ => return Err("one source resource content".into()),
        };
        assert_eq!(bytes, expected);
        let address = SourceAddress::parse(uri)?;
        if selector == "&revision=main" {
            assert_eq!(address.selector("revision").map(str::len), Some(40));
            pinned = Some(uri.clone());
        } else {
            assert_eq!(
                uri,
                &format!("rift://source?namespace=local{selector}&path=file")
            );
        }
    }
    commit_all(root, "advance branch");
    std::fs::remove_file(root.join("file"))?;
    let answer = client
        .read_resource(ReadResourceRequestParams::new(
            pinned.ok_or("resolved commit")?,
        ))
        .await?;
    let [ResourceContents::TextResourceContents { text, .. }] = answer.contents.as_slice() else {
        return Err("committed text".into());
    };
    assert_eq!(text, "committed\r\n");
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn source_resources_keep_the_accepted_root_through_an_alias() -> TestResult {
    let directory = tempfile::tempdir()?;
    let first = directory.path().join("first");
    let second = directory.path().join("second");
    let alias = directory.path().join("alias");
    std::fs::create_dir(&first)?;
    std::fs::create_dir(&second)?;
    std::fs::write(first.join("file"), "first")?;
    std::fs::write(second.join("file"), "second")?;
    std::os::unix::fs::symlink(&first, &alias)?;
    let harness = unsupervised_server(&alias).await?;
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (client, server) = tokio::join!(().serve(a), harness.server.clone().serve(b));
    let client = client?;
    let server = server?;
    let uri = "rift://source?namespace=local&path=file";
    let answer = client
        .read_resource(ReadResourceRequestParams::new(uri))
        .await?;
    let [ResourceContents::TextResourceContents { text, .. }] = answer.contents.as_slice() else {
        return Err("source text".into());
    };
    assert_eq!(text, "first");
    std::fs::remove_file(&alias)?;
    std::os::unix::fs::symlink(&second, &alias)?;
    assert!(
        client
            .read_resource(ReadResourceRequestParams::new(uri))
            .await
            .is_err()
    );
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn change_identities_read_resources_in_a_profile_worktree() -> TestResult {
    use rift_history::fixture::git;
    use rift_protocol::change::ChangeParams;
    let project = captured_profile_project()?;
    let linked = tempfile::tempdir()?;
    let checkout = linked.path().join("checkout");
    git(
        project.path(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            checkout.to_str().ok_or("worktree")?,
        ],
    );
    let checkout = checkout.canonicalize()?;
    std::fs::write(
        checkout.join("docs/lib.rs"),
        "pub fn beacon() -> u8 { 2 }\n",
    )?;
    let workspace =
        crate::RiftMcp::build_settled(project.path(), rift_index::WorkspaceIndexLimits::default())
            .await?;
    let result = workspace
        .change(crate::parameters::Parameters(serde_json::from_value::<
            ChangeParams,
        >(
            serde_json::json!({
            "from": "profile=docs&revision=HEAD",
            "to": format!("profile=docs&worktree={}", checkout.display()),
        })
        )?))
        .await?
        .0;
    let change = result.changes.iter().find(|row| row.after.as_ref().is_some_and(|identity| matches!(identity.source.target(), rift_protocol::identity::SourceTarget::Path(path) if path == "lib.rs"))).ok_or("changed declaration")?;
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (client, served) = tokio::join!(().serve(a), workspace.serve(b));
    let client = client?;
    let served = served?;
    for (identity, expected) in [
        (
            change.before.as_ref().ok_or("before")?,
            "pub fn beacon() -> u8 { 1 }",
        ),
        (
            change.after.as_ref().ok_or("after")?,
            "pub fn beacon() -> u8 { 2 }",
        ),
    ] {
        let answer = client
            .read_resource(ReadResourceRequestParams::new(identity.source.to_string()))
            .await?;
        let [ResourceContents::TextResourceContents { uri, text, .. }] = answer.contents.as_slice()
        else {
            return Err("one source text".into());
        };
        assert_eq!(uri, &identity.source.to_string());
        assert_eq!(text, expected);
        assert_eq!(
            client
                .read_resource(ReadResourceRequestParams::new(uri.clone()))
                .await?
                .contents,
            answer.contents
        );
    }
    client.cancel().await?;
    served.cancel().await?;
    Ok(())
}

fn captured_profile_project() -> TestResult<tempfile::TempDir> {
    use rift_history::fixture::{commit_all, init};
    let project = tempfile::tempdir()?;
    init(project.path());
    std::fs::create_dir(project.path().join("docs"))?;
    std::fs::write(
        project.path().join("rift.toml"),
        "[profiles.docs]\nroot = 'docs'\n",
    )?;
    std::fs::write(
        project.path().join("docs/Cargo.toml"),
        "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
    )?;
    std::fs::write(
        project.path().join("docs/lib.rs"),
        "pub fn beacon() -> u8 { 1 }\n",
    )?;
    commit_all(project.path(), "profile");

    Ok(project)
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one served workspace answers every form of the request"
)]
async fn the_sources_tool_reads_files_and_ranges_as_pages_of_lines() -> TestResult {
    use rmcp::model::CallToolRequestParams;

    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("lib.rs"), "a\nb\nc\n")?;
    std::fs::write(directory.path().join("bytes.txt"), b"a\xff\n")?;
    let harness = unsupervised_server(directory.path()).await?;
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (client, server) = tokio::join!(().serve(a), harness.server.clone().serve(b));
    let client = client?;
    let server = server?;
    let call = |arguments: serde_json::Value| {
        let arguments = arguments.as_object().cloned();
        let mut request = CallToolRequestParams::new("sources");
        request.arguments = arguments;
        client.call_tool(request)
    };

    let answer = call(serde_json::json!({"source": [
        "rift://source?namespace=local&path=lib.rs#2-5",
        "rift://source?namespace=local&path=lib.rs",
    ]}))
    .await?;
    assert_eq!(answer.is_error, Some(false));
    let value = answer
        .structured_content
        .clone()
        .ok_or("structured answer")?;
    let sources = value["sources"].as_array().ok_or("sources")?;
    assert_eq!(sources.len(), 2);
    assert_eq!(
        sources[0]["source"],
        "rift://source?namespace=local&path=lib.rs#2-5"
    );
    assert_eq!(sources[0]["path"], "lib.rs");
    assert_eq!(sources[0]["first_line"], 2);
    assert_eq!(sources[0]["last_line"], 3);
    assert_eq!(sources[0]["text"], "b\nc");
    assert_eq!(sources[1]["first_line"], 1);
    assert_eq!(sources[1]["last_line"], 3);
    assert_eq!(sources[1]["text"], "a\nb\nc");
    assert_eq!(
        (sources[1]["page"].clone(), sources[1]["pages"].clone()),
        (1.into(), 1.into())
    );
    let text = answer
        .content
        .iter()
        .find_map(|block| block.as_text().map(|text| text.text.clone()))
        .ok_or("text block")?;
    assert!(
        text.starts_with(
            "rift://source?namespace=local&path=lib.rs#2-5 | lines 2-3 | page 1/1\ncontext: "
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "\n\nb\nc\n\nrift://source?namespace=local&path=lib.rs | lines 1-3 | page 1/1\n"
        ),
        "{text}"
    );

    let paged = call(serde_json::json!({
        "source": "rift://source?namespace=local&path=lib.rs",
        "page": 2,
        "max_results": 2,
    }))
    .await?
    .structured_content
    .ok_or("structured answer")?;
    assert_eq!(paged["sources"][0]["first_line"], 3);
    assert_eq!(paged["sources"][0]["text"], "c");
    assert_eq!(paged["sources"][0]["pages"], 2);

    let listed = call(serde_json::json!({
        "source": [
            "rift://source?namespace=local&path=lib.rs",
            "rift://source?namespace=local&path=lib.rs#0-1",
            "rift://source?namespace=local&path=missing",
            "rift://source?namespace=local&path=lib.rs#0-900",
            "rift://source?namespace=local&path=bytes.txt",
        ],
        "page": 2,
        "max_results": 2,
    }))
    .await?;
    assert_eq!(listed.is_error, Some(false), "{listed:?}");
    let listed = listed.structured_content.ok_or("structured answer")?;
    let sources = listed["sources"].as_array().ok_or("sources")?;
    assert_eq!(sources.len(), 5, "{listed}");
    assert_eq!(sources[0]["text"], "c");
    assert_eq!(
        sources[1],
        serde_json::json!({
            "source": "rift://source?namespace=local&path=lib.rs#0-1",
            "path": "lib.rs", "text": "", "page": 2, "pages": 1,
        }),
        "the range ends on page 1"
    );
    for (source, path, code) in [
        (&sources[2], "missing", "resource_not_found"),
        (&sources[3], "lib.rs#0-900", "invalid_request"),
        (&sources[4], "bytes.txt", "content_unavailable"),
    ] {
        assert_eq!(
            source["source"],
            format!("rift://source?namespace=local&path={path}")
        );
        assert_eq!(source["code"], code, "{listed}");
    }

    for arguments in [
        serde_json::json!({"source": "rift://source?namespace=local&path=missing"}),
        serde_json::json!({"source": "rift://source?namespace=local&path=lib.rs", "page": 0}),
    ] {
        let failed = call(arguments).await?;
        assert_eq!(failed.is_error, Some(true), "{failed:?}");
    }
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn the_sources_tool_reads_a_range_of_a_file_over_the_resource_bound() -> TestResult {
    use rmcp::model::CallToolRequestParams;

    let directory = tempfile::tempdir()?;
    // Lines of 1000 bytes, more than twice the bytes one resource read returns.
    let line = format!("{}\n", "x".repeat(999));
    std::fs::write(directory.path().join("big.txt"), line.repeat(2200))?;
    std::fs::write(
        directory.path().join("rift.toml"),
        "[search.text]\nlarge_files = 'skip'\n",
    )?;
    let server =
        super::RiftMcp::build_settled(directory.path(), super::WorkspaceIndexLimits::default())
            .await?;
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (client, server) = tokio::join!(().serve(a), server.serve(b));
    let client = client?;
    let server = server?;
    let mut request = CallToolRequestParams::new("sources");
    request.arguments = serde_json::json!({
        "source": "rift://source?namespace=local&path=big.txt#1500000-1501000",
    })
    .as_object()
    .cloned();
    let answer = client.call_tool(request).await?;
    assert_eq!(answer.is_error, Some(false), "{answer:?}");
    let value = answer.structured_content.ok_or("structured answer")?;
    assert_eq!(value["sources"][0]["first_line"], 1501);
    assert_eq!(value["sources"][0]["last_line"], 1501);
    assert_eq!(value["sources"][0]["text"], "x".repeat(999));

    let mut request = CallToolRequestParams::new("sources");
    request.arguments = serde_json::json!({
        "source": "rift://source?namespace=local&path=big.txt",
        "page": 2200,
        "max_results": 1,
    })
    .as_object()
    .cloned();
    let answer = client.call_tool(request).await?;
    assert_eq!(answer.is_error, Some(false), "{answer:?}");
    let value = answer.structured_content.ok_or("structured answer")?;
    assert_eq!(value["sources"][0]["first_line"], 2200);
    assert_eq!(value["sources"][0]["pages"], 2200);
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}

#[tokio::test]
async fn the_sources_tool_reads_a_live_address_in_the_worktree_of_the_context() -> TestResult {
    use rift_history::fixture::{commit_all, git, init};
    use rmcp::model::CallToolRequestParams;

    let directory = tempfile::tempdir()?;
    let main = directory.path().canonicalize()?;
    init(&main);
    std::fs::write(main.join("lib.rs"), "main bytes\n")?;
    commit_all(&main, "add library");
    let agent = main.join(".claude/worktrees/agent-a");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat/agent",
            agent.to_str().ok_or("worktree path")?,
            "HEAD",
        ],
    );
    std::fs::write(agent.join("lib.rs"), "branch bytes\n")?;
    commit_all(&agent, "change library");
    git(&agent, &["tag", "agent-change"]);
    std::fs::write(agent.join("lib.rs"), "agent bytes\nagent end\n")?;
    let server =
        super::RiftMcp::build_settled(&main, super::WorkspaceIndexLimits::default()).await?;
    let (a, b) = tokio::io::duplex(64 * 1024);
    let (client, server) = tokio::join!(().serve(a), server.serve(b));
    let client = client?;
    let server = server?;
    let call = |arguments: serde_json::Value| {
        let mut request = CallToolRequestParams::new("sources");
        request.arguments = arguments.as_object().cloned();
        client.call_tool(request)
    };
    let read = |context: &str| {
        let source = "rift://source?namespace=local&path=lib.rs";
        call(serde_json::json!({"context": context, "source": source}))
    };
    let answer = read("worktree=agent-a").await?;
    assert_eq!(answer.is_error, Some(false), "{answer:?}");
    let value = answer.structured_content.ok_or("structured answer")?;
    assert_eq!(value["sources"][0]["text"], "agent bytes\nagent end");
    assert_eq!(
        value["sources"][0]["source"],
        "rift://source?namespace=local&worktree=agent-a&path=lib.rs"
    );
    let answer = read("worktree=.").await?;
    let value = answer.structured_content.ok_or("structured answer")?;
    assert_eq!(value["sources"][0]["text"], "main bytes");
    // Several addresses of one call, in their order, the refused one among the others.
    for (context, addresses, expected) in [
        (
            "worktree=agent-a",
            [
                "path=lib.rs#12-21",
                "path=missing",
                "path=lib.rs",
                "path=lib.rs#0-5",
            ],
            ["agent end", "", "agent bytes\nagent end", "agent"],
        ),
        (
            "revision=main",
            [
                "path=lib.rs",
                "worktree=agent-a&path=missing",
                "worktree=agent-a&revision=agent-change&path=lib.rs",
                "worktree=agent-a&path=lib.rs",
            ],
            ["main bytes", "", "branch bytes", "main bytes"],
        ),
    ] {
        let start = "rift://source?namespace=local&";
        let addresses = addresses.map(|address| format!("{start}{address}"));
        let answer = call(serde_json::json!({"context": context, "source": addresses})).await?;
        assert_eq!(answer.is_error, Some(false), "{answer:?}");
        let value = answer.structured_content.ok_or("structured answer")?;
        let sources = value["sources"].as_array().ok_or("sources")?;
        assert_eq!(sources.len(), expected.len(), "{value}");
        assert_eq!(sources[1]["code"], "resource_not_found", "{value}");
        for (source, expected) in sources.iter().zip(expected) {
            let text = source["text"].as_str().unwrap_or_default();
            assert_eq!(text, expected, "{context}: {value}");
        }
    }
    client.cancel().await?;
    server.cancel().await?;
    Ok(())
}

/// The answers of `server` to one `sources` call per `context` and list of paths, and the wire
/// error of each refused one.
async fn sources_answers(
    server: &super::RiftMcp,
    calls: &[(String, Vec<&str>)],
) -> TestResult<Vec<serde_json::Value>> {
    use crate::failure::WireFailure as _;

    let mut answers = Vec::with_capacity(calls.len());
    for (context, addresses) in calls {
        let addresses: Vec<_> = addresses
            .iter()
            .map(|address| format!("rift://source?namespace=local&{address}"))
            .collect();
        let request = serde_json::json!({"context": context, "source": addresses});
        let request = crate::parameters::Parameters(serde_json::from_value(request)?);
        answers.push(match server.sources(request).await {
            Ok(answer) => serde_json::to_value(answer.0)?,
            Err(crate::output::ToolFailure::Registered(failure, phase)) => {
                serde_json::to_value(failure.wire_error(phase))?
            }
            Err(failure) => return Err(format!("{failure:?}").into()),
        });
    }
    Ok(answers)
}

/// `sources` answers and refuses local addresses before the first index as it does after it: of
/// a worktree, staged files, a commit, a profile, a registered project and a path the rules leave
/// out.
#[tokio::test]
async fn the_sources_tool_answers_before_the_first_index_as_after_it() -> TestResult {
    use rift_history::fixture::{commit_all, git, init};

    let directory = tempfile::tempdir()?;
    let main = directory.path().canonicalize()?.join("main");
    let sample = directory.path().join("sample");
    std::fs::create_dir_all(main.join("docs"))?;
    std::fs::create_dir(&sample)?;
    std::fs::write(sample.join("lib.rs"), "project bytes\n")?;
    std::fs::write(main.join("docs/guide.md"), "profile bytes\n")?;
    std::fs::write(main.join("lib.rs"), "committed bytes\n")?;
    std::fs::write(main.join("secret.txt"), "excluded bytes\n")?;
    std::fs::write(main.join("ignored.txt"), "excluded bytes\n")?;
    std::fs::write(main.join(".gitignore"), "ignored.txt\n")?;
    let settings = "[server]\nreadiness_timeout = \"1s\"\n[source]\nexclude = ['secret.txt']\n\
                    [profiles.docs]\nroot = 'docs'\n[projects]\nsample = '../sample'\n";
    crate::server::hermetic_workspace(&main, settings)?;
    init(&main);
    commit_all(&main, "add files");
    let agent = directory.path().canonicalize()?.join("agent-a");
    let folder = agent.to_str().ok_or("worktree path")?;
    git(&main, &["worktree", "add", "-q", "-b", "agent-a", folder]);
    std::fs::write(agent.join("lib.rs"), "agent bytes\n")?;
    std::fs::write(main.join("lib.rs"), "staged bytes\n")?;
    git(&main, &["add", "lib.rs"]);
    std::fs::write(main.join("lib.rs"), "main bytes\n")?;

    let assembled = super::RiftMcp::assemble(
        crate::server::absolute_root(&main)?,
        super::WorkspaceIndexLimits::default(),
        None,
        crate::identity::BuildCheckout::Unversioned,
        super::unwatched,
        super::LexicalLane::spawn,
        None,
    )
    .await?;
    let other = format!("worktree={folder}");
    let one = |context: &str, address| (context.to_owned(), vec![address]);
    let calls = [
        one("worktree=.", "path=lib.rs"),
        one(&other, "path=lib.rs"),
        one("worktree=.&staged=true", "path=lib.rs"),
        one("worktree=.&revision=HEAD", "path=lib.rs"),
        one("worktree=.", "profile=docs&path=guide.md"),
        one("worktree=.", "project=sample&path=lib.rs"),
        one("worktree=.", "path=secret.txt"),
        one("worktree=.", "path=ignored.txt"),
        one("worktree=.", "path=.git/config"),
        one("worktree=.", "path=missing.rs"),
        one("worktree=.", "project=unknown&path=lib.rs"),
        one("worktree=.&project=sample", "path=lib.rs"),
        (
            "worktree=.".to_owned(),
            vec!["path=lib.rs", "path=ignored.txt", "path=missing.rs"],
        ),
    ];
    let before = sources_answers(&assembled.server, &calls).await?;
    for (answer, expected) in before.iter().zip([
        "main bytes",
        "agent bytes",
        "staged bytes",
        "committed bytes",
        "profile bytes",
        "project bytes",
    ]) {
        assert_eq!(answer["sources"][0]["text"], expected, "{answer}");
    }
    for (answer, (context, addresses)) in before.iter().zip(&calls).skip(6).take(6) {
        assert!(
            answer["code"].is_string(),
            "{context} {addresses:?}: {answer}"
        );
        let text = answer.to_string();
        assert!(!text.contains("excluded bytes"), "{text}");
        assert!(!text.contains("the index is still"), "{text}");
    }

    let initial = crate::validation::discover_initial_workspace(&assembled.context)
        .await?
        .ok_or("initial discovery was cancelled")?;
    super::finish_preparation(&assembled, initial).await?;
    assert_eq!(sources_answers(&assembled.server, &calls).await?, before);
    Ok(())
}
