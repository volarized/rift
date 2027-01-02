//! Real-binary checks of `rift index`: the counts a sync reports equal what `rift index
//! info` reads afterwards, and the stage lines a pipe reads.

use crate::harness::printed_path;
use crate::test_case;

use std::path::Path;
use std::process::{Command, Output};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn rift(root: &Path, home: &Path, arguments: &[&str]) -> std::io::Result<Output> {
    let binary = std::env::var_os("CARGO_BIN_EXE_rift").expect("test runner provides rift binary");
    let mut command = Command::new(binary);
    test_case::with_test_case_name(&mut command);
    command
        .args(arguments)
        .current_dir(root)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("LANG", "C.UTF-8")
        .env("WT_SESSION", "rift-index-cli")
        .env_remove("CI")
        .env_remove("CLICOLOR_FORCE")
        .output()
}

/// One git command in `root` with a fixed identity and signing off. `root` and every argument
/// that is a canonical Windows path lose their `\\?\` prefix, which Git reads as `//?/`.
fn git(root: &Path, arguments: &[&str]) -> TestResult {
    let mut command = Command::new("git");
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(variable);
    }
    let status = command
        .current_dir(rift_core::without_verbatim_prefix(root))
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Rift Fixture",
            "-c",
            "user.email=fixture@rift.invalid",
        ])
        .args(
            arguments
                .iter()
                .map(|argument| rift_core::without_verbatim_prefix(Path::new(argument))),
        )
        .status()?;
    assert!(status.success(), "git {arguments:?}");
    Ok(())
}

fn json(output: &Output) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    assert!(output.status.success(), "{output:?}");
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn a_sync_reports_the_counts_info_reads_afterwards() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    git(root.path(), &["init", "-q"])?;
    std::fs::write(
        root.path().join("lib.rs"),
        "/// Lights the beacon.\npub fn beacon() {}\n\npub fn caller() {\n    beacon();\n}\n",
    )?;
    std::fs::write(
        root.path().join("README.md"),
        "# Beacon\n\nCall `beacon`.\n",
    )?;
    git(root.path(), &["add", "."])?;
    git(root.path(), &["commit", "-qm", "add source"])?;

    let piped = rift(root.path(), home.path(), &["index", "sync"])?;
    assert!(piped.status.success(), "{piped:?}");
    let stderr = String::from_utf8(piped.stderr)?;
    for stage in [
        "📦 source  indexed",
        "📦 docs    indexed",
        "🔍 history analyzed",
    ] {
        assert!(
            stderr
                .lines()
                .any(|line| line.starts_with("[rift][") && line.contains(stage)),
            "a pipe reads each finished stage once, timestamped: {stderr}"
        );
    }
    let stdout = String::from_utf8(piped.stdout)?;
    assert!(stdout.starts_with("✅ Indexed "), "{stdout}");

    let default = json(&rift(
        root.path(),
        home.path(),
        &["index", "sync", "--json"],
    )?)?;
    let synced = json(&rift(
        root.path(),
        home.path(),
        &["index", "sync", "--initial", "--json"],
    )?)?;
    assert_eq!(synced["command"], "index sync");
    assert_eq!(synced["outcome"], "synced");
    assert_eq!(default, synced);
    let symbols = synced["symbols"].as_u64().unwrap_or_default();
    assert!(symbols >= 2, "{synced}");

    let info = json(&rift(
        root.path(),
        home.path(),
        &["index", "info", "--json"],
    )?)?;
    assert_eq!(info["projects"][0]["symbols"], synced["symbols"], "{info}");
    assert_eq!(info["projects"][0]["edges"], synced["edges"], "{info}");
    Ok(())
}

/// How many of its worktrees `rift index info --worktrees` counts as indexed for the project
/// at `row`, and the contexts of these worktrees.
fn indexed_worktrees(row: &serde_json::Value) -> (Option<u64>, Vec<&str>) {
    let trees = &row["worktrees"];
    let indexed = trees["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|item| item["state"] == "indexed")
                .filter_map(|item| item["context"].as_str())
                .collect()
        })
        .unwrap_or_default();
    (trees["indexed"].as_u64(), indexed)
}

/// Without a server, a plain sync marks the worktree it ran in as indexed: the main worktree,
/// then a linked one. A later `--worktrees` skips both.
#[test]
fn a_plain_sync_marks_its_worktree_as_indexed() -> TestResult {
    let (_directory, main, worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    let info = || -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        json(&rift(
            &main,
            home.path(),
            &["index", "info", "--worktrees", "--json"],
        )?)
    };
    json(&rift(&main, home.path(), &["index", "sync", "--json"])?)?;
    let own = info()?;
    assert_eq!(
        indexed_worktrees(&own["projects"][0]),
        (Some(1), vec!["worktree=."]),
        "{own}"
    );

    json(&rift(
        &worktrees[1],
        home.path(),
        &["index", "sync", "--json"],
    )?)?;
    let both = info()?;
    assert_eq!(
        indexed_worktrees(&both["projects"][0]),
        (Some(2), vec!["worktree=.", "worktree=codex-1"]),
        "{both}"
    );

    let rest = rift(&main, home.path(), &["index", "sync", "--worktrees"])?;
    assert!(rest.status.success(), "{rest:?}");
    let stderr = String::from_utf8(rest.stderr)?;
    for name in [".", "codex-1"] {
        assert!(
            stderr.contains(&format!("Worktree {name} is indexed at HEAD ")),
            "{name}: {stderr}"
        );
    }
    Ok(())
}

/// A plain sync whose worktree state cannot be stored keeps its index and says why: on stderr,
/// or in the JSON outcome. `--quiet` hides the line. A sync that names the worktree fails.
#[test]
fn a_plain_sync_keeps_its_index_when_the_state_cannot_be_stored() -> TestResult {
    let (_directory, main, _worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    let state = main.join(".git/.rift");
    std::fs::create_dir_all(&state)?;
    std::fs::write(state.join("worktree-state"), "not a folder")?;
    let unmarked = "The index is built, but its worktree is not marked as indexed: ";

    for flag in [None, Some("--quiet"), Some("--json")] {
        let mut arguments = vec!["index", "sync"];
        arguments.extend(flag);
        let synced = rift(&main, home.path(), &arguments)?;
        assert!(synced.status.success(), "{synced:?}");
        let stderr = String::from_utf8_lossy(&synced.stderr);
        assert_eq!(
            stderr.contains(unmarked),
            flag.is_none(),
            "{flag:?}: {stderr}"
        );
        if flag == Some("--json") {
            let outcome = json(&synced)?;
            assert_eq!(outcome["outcome"], "synced", "{outcome}");
            assert!(outcome["unmarked"].is_string(), "{outcome}");
        }
    }

    let named = rift(&main, home.path(), &["index", "sync", "--worktree", "."])?;
    assert_eq!(named.status.code(), Some(1), "{named:?}");
    Ok(())
}

/// A sync that names a worktree whose Git status cannot be read fails before it builds.
#[test]
fn a_worktree_sync_with_an_unreadable_status_fails_before_the_build() -> TestResult {
    let (_directory, main, _worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    std::fs::write(main.join(".git/index"), "not a Git index")?;

    let failed = rift(&main, home.path(), &["index", "sync", "--worktree", "."])?;
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("read working tree status"), "{stderr}");
    let database = rift_index::DatabaseName::Index.path(&main.join(".git/.rift"));
    assert!(!database.exists(), "no build started: {stderr}");
    Ok(())
}

/// `rift index sync --projects` marks the main worktree of each registered repository as
/// indexed.
#[test]
fn a_sync_of_every_project_marks_each_main_worktree_as_indexed() -> TestResult {
    use rift_history::fixture::{commit_all, init};

    let directory = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = directory.path().join("example-project");
    let web = directory.path().join("web");
    for (folder, function) in [(&root, "beacon"), (&web, "page")] {
        std::fs::create_dir(folder)?;
        init(folder);
        std::fs::write(folder.join("lib.rs"), format!("pub fn {function}() {{}}\n"))?;
    }
    std::fs::write(root.join("rift.toml"), "[projects]\nweb = \"../web\"\n")?;
    commit_all(&root, "add source");
    commit_all(&web, "add source");

    json(&rift(
        &root,
        home.path(),
        &["index", "sync", "--projects", "--json"],
    )?)?;
    for folder in [&root, &web] {
        let info = json(&rift(
            folder,
            home.path(),
            &["index", "info", "--worktrees", "--json"],
        )?)?;
        assert_eq!(
            indexed_worktrees(&info["projects"][0]),
            (Some(1), vec!["worktree=."]),
            "{info}"
        );
    }
    Ok(())
}

/// The count the finished `docs` stage line of `stderr` names.
fn docs_line_pages(stderr: &str) -> Option<u64> {
    let line = stderr
        .lines()
        .find(|line| line.contains("📦 docs    indexed"))?;
    let count = line.split("indexed").nth(1)?.split_whitespace().next()?;
    count.replace(',', "").parse().ok()
}

#[test]
fn a_sync_names_the_documentation_pages_it_wrote_on_the_docs_line() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    git(root.path(), &["init", "-q"])?;
    std::fs::create_dir_all(root.path().join("src"))?;
    std::fs::create_dir_all(root.path().join("docs"))?;
    std::fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname = \"beacon\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    std::fs::write(root.path().join("src/lib.rs"), "pub fn beacon() {}\n")?;
    std::fs::write(
        root.path().join("pyproject.toml"),
        "[project]\nname = \"beacon\"\nversion = \"0.1.0\"\n",
    )?;
    std::fs::write(root.path().join("beacon.py"), "def beacon():\n    pass\n")?;
    std::fs::write(
        root.path().join("README.md"),
        "# Beacon\n\nCall `beacon`.\n",
    )?;
    std::fs::write(
        root.path().join("docs/guide.md"),
        "# Guide\n\nLight the beacon.\n",
    )?;
    std::fs::write(
        root.path().join("rift.toml"),
        "[languages.python]\nlsp = { embedded = 'ty' }\n[languages.rust]\nlsp = { package_manager = 'cargo' }\n",
    )?;
    git(root.path(), &["add", "."])?;
    git(root.path(), &["commit", "-qm", "add source"])?;

    let piped = rift(root.path(), home.path(), &["index", "sync", "--full"])?;
    assert!(piped.status.success(), "{piped:?}");
    let stderr = String::from_utf8(piped.stderr)?;
    let pages = docs_line_pages(&stderr);
    assert!(
        pages.is_some_and(|pages| pages >= 2),
        "the docs line names the README and the guide: {stderr}"
    );

    let synced = json(&rift(
        root.path(),
        home.path(),
        &["index", "sync", "--full", "--json"],
    )?)?;
    assert_eq!(synced["pages"].as_u64(), pages, "{synced}");
    Ok(())
}

/// Writes a `.rift` folder in `root` holding an index of `index_bytes`, a store file of
/// `store_bytes`, and the counts `symbols` and `edges`; returns the folder's total bytes.
fn indexed_project(
    root: &Path,
    index_bytes: usize,
    store_bytes: usize,
    symbols: u64,
) -> std::io::Result<u64> {
    let state = root.join(".rift");
    std::fs::create_dir_all(state.join("store"))?;
    std::fs::write(state.join("index"), vec![0_u8; index_bytes])?;
    std::fs::write(state.join("index-wal"), vec![0_u8; 64])?;
    std::fs::write(state.join("store").join("segment"), vec![0_u8; store_bytes])?;
    let counts = format!(
        r#"{{"revision":"r","symbols":{symbols},"edges":{}}}"#,
        symbols * 2
    );
    std::fs::write(state.join("index-counts.json"), &counts)?;
    let total = index_bytes + 64 + store_bytes + counts.len();
    Ok(u64::try_from(total).unwrap_or(u64::MAX))
}

/// A committed repository with three detached worktrees, all canonical.
fn repository_with_worktrees() -> Result<
    (
        tempfile::TempDir,
        std::path::PathBuf,
        Vec<std::path::PathBuf>,
    ),
    Box<dyn std::error::Error>,
> {
    use rift_history::fixture::{commit_all, git as repository_git, init};

    let directory = tempfile::tempdir()?;
    let main = directory.path().join("example-project");
    std::fs::create_dir(&main)?;
    init(&main);
    std::fs::write(main.join("lib.rs"), "pub fn beacon() {}\n")?;
    commit_all(&main, "add source");
    let mut worktrees = Vec::new();
    for name in ["agent-a", "codex-1", "agent-b"] {
        let path = directory.path().join(name);
        repository_git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                path.to_str().ok_or("temporary path is UTF-8")?,
                "HEAD",
            ],
        );
        worktrees.push(std::fs::canonicalize(path)?);
    }
    let main = std::fs::canonicalize(main)?;
    Ok((directory, main, worktrees))
}

/// Background worktree indexing is off on Windows: a sync indexes the two newest worktrees of
/// [`repository_with_worktrees`] there. Every other system indexes them by itself.
fn index_newest_worktrees_on_windows(main: &Path, home: &Path) -> TestResult {
    if cfg!(windows) {
        for worktree in [".", "agent-b"] {
            let synced = rift(main, home, &["index", "sync", "--worktree", worktree])?;
            assert!(synced.status.success(), "{synced:?}");
        }
    }
    Ok(())
}

/// One repository reports the same indexed worktree count through the CLI and MCP.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn info_map_and_server_status_agree_on_worktree_counts() -> TestResult {
    use crate::workspace_client::{await_worktree_ready, resource_json, resource_text};
    use rift_mcp::{BuildCheckout, TokenCheck, serve_repository_elected};
    use rmcp::ServiceExt as _;
    use rmcp::model::ReadResourceRequestParams;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    let (_directory, main, _worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    let port = crate::serving_port::assigned_port()?;
    std::fs::write(
        main.join("rift.toml"),
        format!(
            "{}[server]\nport = {port}\nworkspaces = 2\n",
            crate::hermetic_search::HERMETIC_TABLES
        ),
    )?;
    crate::global_api::configure_empty(&main)?;
    let serving = rift_mcp::repository::repository_serving(&main).ok_or("fixture repository")?;
    let shutdown = CancellationToken::new();
    let server = serve_repository_elected(
        serving,
        shutdown.clone(),
        rift_index::WorkspaceIndexLimits::default(),
        TokenCheck::Skipped,
        BuildCheckout::Unversioned,
    )
    .await?;
    let config = StreamableHttpClientTransportConfig::with_uri(format!(
        "http://127.0.0.1:{}/api/mcp",
        server.port(),
    ));
    let client = ().serve(StreamableHttpClientTransport::from_config(config)).await?;
    await_worktree_ready(&client, "worktree=.").await?;
    index_newest_worktrees_on_windows(&main, home.path())?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    let map = loop {
        let answer = client
            .read_resource(ReadResourceRequestParams::new("rift://map"))
            .await?;
        let map = resource_json(&answer, "rift://map")?;
        let rows = map["worktrees"].as_array().ok_or("map worktrees")?;
        let indexed = rows
            .iter()
            .filter(|row| row["state"]["state"] == "indexed")
            .count();
        if indexed == 2
            && rows.iter().all(|row| {
                matches!(
                    row["state"]["state"].as_str(),
                    Some("indexed" | "not_indexed")
                )
            })
        {
            assert_eq!(rows.len(), 4, "{map}");
            let text = resource_text(&answer, "rift://map")?;
            assert!(
                text.contains("worktrees (2/4 indexed, the 2 newest)"),
                "{text}"
            );
            break map;
        }
        assert!(tokio::time::Instant::now() < deadline, "{map}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let rows = map["worktrees"].as_array().ok_or("map worktrees")?;
    let indexed = rows
        .iter()
        .filter(|row| row["state"]["state"] == "indexed")
        .count();
    let info = json(&rift(
        &main,
        home.path(),
        &["index", "info", "--worktrees", "--json"],
    )?)?;
    let status = json(&rift(&main, home.path(), &["server", "status", "--json"])?)?;
    for counts in [&info["projects"][0]["worktrees"], &status["worktrees"]] {
        assert_eq!(counts["indexed"], indexed, "{counts}");
        assert_eq!(counts["total"], rows.len(), "{counts}");
    }
    assert_eq!(status["worktrees"]["limit"], 2, "{status}");
    let info_text = rift(&main, home.path(), &["index", "info", "--worktrees"])?;
    assert!(info_text.status.success(), "{info_text:?}");
    let info_text = String::from_utf8(info_text.stdout)?;
    assert!(info_text.contains("worktrees: 2/4 indexed"), "{info_text}");
    let status_text = rift(&main, home.path(), &["server", "status"])?;
    assert!(status_text.status.success(), "{status_text:?}");
    let status_text = String::from_utf8(status_text.stdout)?;
    assert!(status_text.contains("2/4 indexed"), "{status_text}");

    client.cancel().await?;
    shutdown.cancel();
    let (guard, _, stopped) = server.stopped(Duration::from_secs(10)).await;
    stopped?;
    drop(guard);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn served_sync_refuses_an_invalid_selected_worktree_before_writing() -> TestResult {
    use rift_mcp::{BuildCheckout, TokenCheck, serve_repository_elected};
    use rift_protocol::lock::{IndexSyncMode, IndexSyncRequest};
    use std::time::Duration;
    let (_directory, main, worktrees) = repository_with_worktrees()?;
    let selected = &worktrees[0];
    let home = tempfile::tempdir()?;
    let serving = rift_mcp::repository::repository_serving(&main).ok_or("repository")?;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let server = serve_repository_elected(
        serving,
        shutdown.clone(),
        rift_index::WorkspaceIndexLimits::default(),
        TokenCheck::Skipped,
        BuildCheckout::Unversioned,
    )
    .await?;
    let lock = rift_mcp::read_serving(&main).ok_or("server lock")?;
    std::fs::write(selected.join("rift.toml"), "[server]\nnum_worker = 2\n")?;
    let output = rift(selected, home.path(), &["index", "sync", "--json"])?;
    assert!(!output.status.success(), "{output:?}");
    let failure: serde_json::Value = serde_json::from_slice(&output.stderr)?;
    assert_eq!(failure["error"]["key"], "server.num_worker", "{failure}");
    assert_eq!(
        failure["error"]["path"],
        selected
            .canonicalize()?
            .join("rift.toml")
            .to_string_lossy()
            .as_ref()
    );

    let request = IndexSyncRequest {
        mode: IndexSyncMode::Initial,
        max_revisions: Some(1),
    };
    let mut job = rift_mcp::request_index_sync(&lock, selected, request)
        .await
        .map_err(|error| error.to_string())?;
    tokio::time::timeout(Duration::from_secs(30), async {
        while !job.state.ended() {
            tokio::time::sleep(Duration::from_millis(20)).await;
            job = rift_mcp::read_index_sync(&lock, selected, job.id)
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok::<_, String>(())
    })
    .await??;
    assert_eq!(
        job.failure.ok_or("sync must fail")?.slug,
        "rift.core.configuration_malformed"
    );
    assert!(job.reached.is_empty());
    shutdown.cancel();
    let (guard, _, stopped) = server.stopped(Duration::from_secs(10)).await;
    stopped?;
    drop(guard);
    Ok(())
}

/// A sync handed to a repository server that builds another worktree waits in its queue:
/// the CLI in the third worktree prints the queued line with its place, then the result,
/// and never refuses the sync.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_waits_in_the_queue() -> TestResult {
    use rift_mcp::test_hold::{blocked, hold, hold_after_first_turn};
    use rift_mcp::{BuildCheckout, TokenCheck, serve_repository_elected};
    use rift_protocol::lock::{IndexSyncMode, IndexSyncRequest};
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    use tokio_util::sync::CancellationToken;

    let (_directory, main, worktrees) = repository_with_worktrees()?;
    let (held_root, queued_root, third_root) = (&worktrees[0], &worktrees[1], &worktrees[2]);
    let serving = rift_mcp::repository::repository_serving(&main).ok_or("fixture repository")?;
    let shutdown = CancellationToken::new();
    let server = serve_repository_elected(
        serving,
        shutdown.clone(),
        rift_index::WorkspaceIndexLimits::default(),
        TokenCheck::Skipped,
        BuildCheckout::Unversioned,
    )
    .await?;
    let lock = rift_mcp::read_serving(&main).ok_or("the server published its lock")?;
    let request = || IndexSyncRequest {
        mode: IndexSyncMode::Initial,
        max_revisions: Some(1),
    };

    // The first worktree's build keeps the lane; the second waits in line behind it.
    let first_hold = hold_after_first_turn(held_root);
    let second_hold = hold(queued_root);
    let third_hold = hold(third_root);
    rift_mcp::request_index_sync(&lock, held_root, request())
        .await
        .map_err(|failure| failure.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !blocked(held_root) {
        assert!(Instant::now() < deadline, "the first build takes the lane");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let second = rift_mcp::request_index_sync(&lock, queued_root, request())
        .await
        .map_err(|failure| failure.to_string())?;
    assert_eq!(second.position, Some(1), "{second:?}");
    // Asked worktrees go newest first, so the CLI's sync takes place 1.

    let home = tempfile::tempdir()?;
    let binary = std::env::var_os("CARGO_BIN_EXE_rift").expect("test runner provides rift binary");
    let mut command = std::process::Command::new(binary);
    test_case::with_test_case_name(&mut command);
    let mut child = command
        .args(["index", "sync"])
        .current_dir(third_root)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("LANG", "C.UTF-8")
        .env("WT_SESSION", "rift-index-cli")
        .env_remove("CI")
        .env_remove("CLICOLOR_FORCE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = child.stderr.take().ok_or("piped stderr")?;
    let (lines, read) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let mut seen = Vec::new();
    let queued = loop {
        match read.recv_timeout(Duration::from_secs(60)) {
            Ok(line) if line.contains("queued, place") => break line,
            Ok(line) => seen.push(line),
            Err(_) => return Err(format!("the CLI never printed its place: {seen:?}").into()),
        }
    };
    assert!(queued.ends_with("queued, place 1"), "{queued}");

    drop(first_hold);
    drop(second_hold);
    drop(third_hold);
    let output = tokio::task::spawn_blocking(move || child.wait_with_output()).await??;
    reader.join().map_err(|_| "the stderr reader panicked")?;
    let rest: Vec<String> = read.try_iter().collect();
    assert!(output.status.success(), "{output:?} {rest:?}");
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.starts_with("✅ Indexed "), "{stdout}");
    assert!(
        !rest.iter().any(|line| line.contains("index_sync_served")),
        "{rest:?}"
    );
    shutdown.cancel();
    drop(server);
    Ok(())
}

/// A root declaring a `dev` profile and registering `alpha` and `beta`, where `beta`
/// declares its own `dev` profile; each folder holds one Rust file.
fn registered_root() -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    std::fs::write(
        root.join("rift.toml"),
        "[projects]\nalpha = \"alpha\"\nbeta = \"beta\"\n\n[profiles.dev]\nroot = 'dev'\n",
    )?;
    for (folder, function) in [
        ("", "root"),
        ("dev", "root_dev"),
        ("alpha", "alpha"),
        ("beta", "beta"),
        ("beta/dev", "dev"),
    ] {
        let folder = root.join(folder);
        std::fs::create_dir_all(&folder)?;
        std::fs::write(
            folder.join("lib.rs"),
            format!(
                "pub fn {function}() {{}}\n\npub fn {function}_caller() {{\n    {function}();\n}}\n"
            ),
        )?;
    }
    std::fs::write(
        root.join("beta").join("rift.toml"),
        "[profiles.dev]\nroot = 'dev'\n",
    )?;
    Ok(workspace)
}

/// The project and profile of each entry of a `--projects` sync document.
fn synced_scopes(document: &serde_json::Value) -> Vec<(Option<&str>, Option<&str>, &str)> {
    document["indexes"]
        .as_array()
        .map(|indexes| {
            indexes
                .iter()
                .map(|index| {
                    (
                        index["project"].as_str(),
                        index["profile"].as_str(),
                        index["outcome"].as_str().unwrap_or_default(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn sync_projects_covers_every_registered_project_and_profile_and_sums_them() -> TestResult {
    let workspace = registered_root()?;
    let home = tempfile::tempdir()?;
    let root = workspace.path();

    let own = json(&rift(root, home.path(), &["index", "sync", "--json"])?)?;
    assert_eq!(own["outcome"], "synced", "{own}");
    assert!(
        !root.join("alpha").join(".rift").exists(),
        "the root alone syncs"
    );

    let projects = json(&rift(
        root,
        home.path(),
        &["index", "sync", "--projects", "--json"],
    )?)?;
    assert_eq!(projects["command"], "index sync");
    assert_eq!(projects["outcome"], "synced_projects", "{projects}");
    assert_eq!(
        synced_scopes(&projects),
        [
            (None, None, "synced"),
            (None, Some("dev"), "synced"),
            (Some("alpha"), None, "synced"),
            (Some("beta"), None, "synced"),
            (Some("beta"), Some("dev"), "synced"),
        ],
        "{projects}"
    );
    for total in ["symbols", "edges", "pages", "revisions"] {
        let summed: u64 = projects["indexes"]
            .as_array()
            .ok_or("indexes")?
            .iter()
            .map(|index| index[total].as_u64().unwrap_or_default())
            .sum();
        assert_eq!(
            projects[total].as_u64(),
            Some(summed),
            "{total}: {projects}"
        );
    }
    assert!(
        projects["symbols"].as_u64().unwrap_or_default() >= 10,
        "{projects}"
    );
    assert_eq!(projects["failed"], 0, "{projects}");

    let piped = rift(root, home.path(), &["index", "sync", "--projects"])?;
    assert!(piped.status.success(), "{piped:?}");
    let stderr = String::from_utf8(piped.stderr)?;
    for block in [
        "index local\n",
        "index local:dev\n",
        "index local@alpha\n",
        "index local@beta\n",
        "index local@beta:dev\n",
    ] {
        assert!(stderr.contains(block), "{block}: {stderr}");
    }
    let stdout = String::from_utf8(piped.stdout)?;
    assert!(stdout.contains("local:dev: "), "{stdout}");
    assert!(stdout.contains("local@beta:dev: "), "{stdout}");
    assert!(
        stdout
            .lines()
            .last()
            .is_some_and(|line| line.starts_with("✅ Indexed ") && line.contains(" in 5 indexes.")),
        "{stdout}"
    );
    let quiet = rift(
        root,
        home.path(),
        &["index", "sync", "--projects", "--quiet"],
    )?;
    let quiet = String::from_utf8(quiet.stdout)?;
    assert_eq!(quiet.lines().count(), 1, "{quiet}");
    Ok(())
}

#[test]
fn sync_projects_keeps_syncing_past_a_failed_index_and_names_it() -> TestResult {
    let workspace = registered_root()?;
    let home = tempfile::tempdir()?;
    let root = workspace.path();
    std::fs::write(root.join("alpha").join(".rift"), "not a folder")?;

    let output = rift(
        root,
        home.path(),
        &["index", "sync", "--projects", "--json"],
    )?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        synced_scopes(&document),
        [
            (None, None, "synced"),
            (None, Some("dev"), "synced"),
            (Some("alpha"), None, "failed"),
            (Some("beta"), None, "synced"),
            (Some("beta"), Some("dev"), "synced"),
        ],
        "{document}"
    );
    assert_eq!(document["failed"], 1, "{document}");
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("index_operation_incomplete"), "{stderr}");
    assert!(stderr.contains("1 of 5 indexes: local@alpha: "), "{stderr}");
    Ok(())
}

#[test]
fn compact_prints_its_start_line_first_then_each_step() -> TestResult {
    let workspace = registered_root()?;
    let home = tempfile::tempdir()?;
    let root = workspace.path();
    let synced = rift(root, home.path(), &["index", "sync"])?;
    assert!(synced.status.success(), "{synced:?}");

    let compacted = rift(root, home.path(), &["index", "compact"])?;
    assert!(compacted.status.success(), "{compacted:?}");
    let stderr = String::from_utf8(compacted.stderr)?;
    let lines: Vec<_> = stderr.lines().collect();
    assert!(
        lines.first().is_some_and(
            |line| line.starts_with("[rift][") && line.contains("🧹 Compacting the index")
        ),
        "the start line comes first: {stderr}"
    );
    let steps: Vec<_> = lines
        .iter()
        .skip(1)
        .filter_map(|line| line.split_once("🧹 ").map(|(_, step)| step))
        .collect();
    assert_eq!(
        steps,
        [
            "compacting the repository index",
            "0 of 2 tables",
            "optimizing the documentation search table",
            "1 of 2 tables",
            "optimizing the source text table",
            "2 of 2 tables",
            "folding the write-ahead log into the index",
        ],
        "{stderr}"
    );
    let quiet = rift(root, home.path(), &["index", "compact", "--quiet"])?;
    assert!(quiet.stderr.is_empty(), "{quiet:?}");
    Ok(())
}

#[test]
fn repository_compact_reports_completed_search_tables() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    git(root.path(), &["init", "-q"])?;
    std::fs::write(root.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    git(root.path(), &["add", "lib.rs"])?;
    git(root.path(), &["commit", "-qm", "add source"])?;
    json(&rift(
        root.path(),
        home.path(),
        &["index", "sync", "--json"],
    )?)?;
    let compacted = rift(root.path(), home.path(), &["index", "compact"])?;
    assert!(compacted.status.success(), "{compacted:?}");
    let stderr = String::from_utf8(compacted.stderr)?;
    let tables: Vec<_> = stderr
        .lines()
        .filter_map(|line| line.split_once("🧹 ").map(|(_, action)| action))
        .filter(|action| action.ends_with(" tables"))
        .collect();
    assert_eq!(
        tables,
        [
            "0 of 5 tables",
            "1 of 5 tables",
            "2 of 5 tables",
            "3 of 5 tables",
            "4 of 5 tables",
            "5 of 5 tables"
        ],
        "{stderr}"
    );
    Ok(())
}

#[test]
fn compact_projects_covers_every_served_index_and_keeps_going_past_a_failure() -> TestResult {
    let workspace = registered_root()?;
    let home = tempfile::tempdir()?;
    let root = workspace.path();
    let synced = rift(root, home.path(), &["index", "sync", "--projects"])?;
    assert!(synced.status.success(), "{synced:?}");

    let own = json(&rift(root, home.path(), &["index", "compact", "--json"])?)?;
    assert_eq!(own["outcome"], "compacted", "{own}");

    let projects = json(&rift(
        root,
        home.path(),
        &["index", "compact", "--projects", "--json"],
    )?)?;
    assert_eq!(projects["command"], "index compact");
    assert_eq!(projects["outcome"], "compacted_projects", "{projects}");
    let compacted = [
        (None, None, "compacted"),
        (None, Some("dev"), "compacted"),
        (Some("alpha"), None, "compacted"),
        (Some("beta"), None, "compacted"),
        (Some("beta"), Some("dev"), "compacted"),
    ];
    assert_eq!(synced_scopes(&projects), compacted, "{projects}");
    let before: u64 = projects["indexes"]
        .as_array()
        .ok_or("indexes")?
        .iter()
        .map(|index| index["bytes_before"].as_u64().unwrap_or_default())
        .sum();
    assert_eq!(
        projects["bytes_before"].as_u64(),
        Some(before),
        "{projects}"
    );

    std::fs::remove_dir_all(root.join("alpha").join(".rift"))?;
    std::fs::write(root.join("alpha").join(".rift"), "not a folder")?;
    let output = rift(
        root,
        home.path(),
        &["index", "compact", "--projects", "--json"],
    )?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let document: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let mut expected = compacted;
    expected[2].2 = "failed";
    assert_eq!(synced_scopes(&document), expected, "{document}");
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("index_operation_incomplete"), "{stderr}");
    assert!(
        stderr.contains("compaction failed for 1 of 5 indexes: local@alpha: "),
        "{stderr}"
    );
    Ok(())
}

/// On a terminal reader's stdout, `--projects` names each index on its own line, a failed one
/// with its error, and ends with the totals of the indexes that finished and how many of
/// all of them failed: for a sync and for a compaction alike.
#[test]
fn sync_and_compact_projects_print_each_index_and_the_failed_count() -> TestResult {
    let workspace = registered_root()?;
    let home = tempfile::tempdir()?;
    let root = workspace.path();
    let synced = rift(root, home.path(), &["index", "sync", "--projects"])?;
    assert!(synced.status.success(), "{synced:?}");
    let compacted = rift(root, home.path(), &["index", "compact", "--projects"])?;
    assert!(compacted.status.success(), "{compacted:?}");
    let stdout = String::from_utf8(compacted.stdout)?;
    let lines: Vec<&str> = stdout.lines().collect();
    for label in [
        "local:",
        "local:dev:",
        "local@alpha:",
        "local@beta:",
        "local@beta:dev:",
    ] {
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.split_whitespace().any(|word| word == label))
                .count(),
            1,
            "{label}: {stdout}"
        );
    }
    assert!(
        lines
            .last()
            .is_some_and(|line| line.contains("Compacted 5 indexes.")),
        "{stdout}"
    );

    std::fs::remove_dir_all(root.join("alpha").join(".rift"))?;
    std::fs::write(root.join("alpha").join(".rift"), "not a folder")?;
    let failed_sync = rift(root, home.path(), &["index", "sync", "--projects"])?;
    assert_eq!(failed_sync.status.code(), Some(1), "{failed_sync:?}");
    let stdout = String::from_utf8(failed_sync.stdout)?;
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.split_whitespace().any(|word| word == "local@alpha:"))
            .count(),
        1,
        "{stdout}"
    );
    let summary = lines.last().ok_or("a summary line")?;
    assert!(
        summary.contains(" in 4 indexes.") && summary.contains("1 of 5 failed."),
        "{stdout}"
    );

    let failed_compact = rift(root, home.path(), &["index", "compact", "--projects"])?;
    assert_eq!(failed_compact.status.code(), Some(1), "{failed_compact:?}");
    let stdout = String::from_utf8(failed_compact.stdout)?;
    let summary = stdout.lines().last().ok_or("a summary line")?;
    assert!(
        summary.contains("Compacted 4 indexes.") && summary.contains("1 of 5 failed."),
        "{stdout}"
    );
    Ok(())
}

/// A sync that leaves files out and splits a file into chunks keeps its warnings off the
/// stage lines: after the last stage line each kind prints as one group with its count,
/// five paths and the rest counted, and its hint, and each named file prints once.
#[test]
fn sync_warnings_print_below_the_stage_lines_grouped_by_kind() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    git(root.path(), &["init", "-q"])?;
    std::fs::write(
        root.path().join("rift.toml"),
        "[search.text]\nmax_chunk = \"1kb\"\n",
    )?;
    std::fs::write(root.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    for number in 0..70 {
        std::fs::write(
            root.path().join(format!("blob{number:02}.rs")),
            b"pub fn held() {}\n\0\0\0\n",
        )?;
    }
    std::fs::write(
        root.path().join("GUIDE.md"),
        "Lights the beacon before the caller runs.\n".repeat(200),
    )?;
    git(root.path(), &["add", "."])?;
    git(root.path(), &["commit", "-qm", "add source"])?;

    let piped = rift(root.path(), home.path(), &["index", "sync"])?;
    assert!(piped.status.success(), "{piped:?}");
    let stderr = String::from_utf8(piped.stderr)?;
    let lines: Vec<&str> = stderr.lines().collect();
    let last_stage = lines
        .iter()
        .rposition(|line| line.starts_with("[rift]["))
        .expect("stage lines print");
    let left_out = lines
        .iter()
        .position(|line| line.contains("70 files left out of the index"))
        .unwrap_or_else(|| panic!("left-out group: {stderr}"));
    let chunked = lines
        .iter()
        .position(|line| line.contains("1 file past search.text.max_chunk"))
        .unwrap_or_else(|| panic!("chunked group: {stderr}"));
    assert!(last_stage < left_out && left_out < chunked, "{stderr}");
    let group = &lines[left_out + 1..chunked];
    assert_eq!(
        group.iter().filter(|line| line.contains("blob")).count(),
        5,
        "{stderr}"
    );
    assert!(
        group.iter().any(|line| line.contains("and 65 more")),
        "{stderr}"
    );
    assert!(
        group
            .iter()
            .any(|line| line.contains("exclude the files in [source]"))
    );
    assert!(
        lines[chunked + 1..]
            .iter()
            .any(|line| line.contains("GUIDE.md")),
        "{stderr}"
    );
    let hint = chunked
        + 1
        + lines[chunked + 1..]
            .iter()
            .position(|line| line.contains("increase search.text.max_chunk"))
            .unwrap_or_else(|| panic!("chunked hint: {stderr}"));
    assert!(hint > chunked, "{stderr}");
    // Each named file prints once: in its group, never again as a log record.
    for path in [
        "blob00.rs",
        "blob01.rs",
        "blob02.rs",
        "blob03.rs",
        "blob04.rs",
        "GUIDE.md",
    ] {
        assert_eq!(stderr.matches(path).count(), 1, "{path}: {stderr}");
    }

    let synced = json(&rift(
        root.path(),
        home.path(),
        &["index", "sync", "--json"],
    )?)?;
    assert_eq!(synced["warnings"][0]["kind"], "left_out", "{synced}");
    assert_eq!(
        synced["warnings"][0]["paths"].as_array().map(Vec::len),
        Some(70),
        "{synced}"
    );
    assert_eq!(synced["warnings"][1]["kind"], "chunked", "{synced}");
    assert_eq!(synced["warnings"][1]["paths"][0], "GUIDE.md", "{synced}");
    Ok(())
}

/// A slow step prints again with elapsed seconds. A new untimed step still counts.
fn trim_steps(stderr: &str) -> Result<Vec<&str>, regex::Error> {
    let elapsed = regex::Regex::new(r" \([0-9]+\.[0-9] s\)$")?;
    let mut steps = Vec::new();
    for line in stderr.lines() {
        let step = line.split_once("🧹 ").map_or(line, |(_, step)| step);
        if let Some(time) = elapsed.find(step)
            && steps.last().copied() == Some(&step[..time.start()])
        {
            continue;
        }
        steps.push(step);
    }
    steps.retain(|step| step.contains("trimming"));
    Ok(steps)
}

#[test]
fn prune_counts_new_trim_steps_but_not_elapsed_time_updates() -> TestResult {
    let step = "local@beta:dev trimming old Git revisions";
    let lines = format!(
        "[rift][18:33:57] 🧹 {step}\n[rift][18:33:58] 🧹 {step} (0.9 s)\n\
         [rift][18:33:59] 🧹 {step} (1.8 s)\n[rift][18:34:00] 🧹 {step}"
    );
    assert_eq!(trim_steps(&lines)?, [step, step]);
    Ok(())
}

#[test]
fn prune_names_the_profile_on_each_worktree_bar() -> TestResult {
    let workspace = registered_root()?;
    let home = tempfile::tempdir()?;
    let project = workspace.path().join("beta");
    git(&project, &["init", "-q"])?;
    git(&project, &["add", "."])?;
    git(&project, &["commit", "-qm", "project with a profile"])?;
    std::fs::write(project.join("dev/lib.rs"), "pub fn changed() {}\n")?;
    git(&project, &["commit", "-qam", "second version"])?;
    let synced = rift(&project.join("dev"), home.path(), &["index", "sync"])?;
    assert!(synced.status.success(), "{synced:?}");
    std::fs::write(
        project.join("rift.toml"),
        "[profiles.dev]\nroot = 'dev'\n[providers.history]\nmax_revisions = 1\n",
    )?;
    let result = rift(
        workspace.path(),
        home.path(),
        &["index", "prune", "--projects"],
    )?;
    assert!(result.status.success(), "{result:?}");
    let stderr = String::from_utf8(result.stderr)?;
    assert!(
        stderr.contains("1 of 1 checking local@beta:dev"),
        "{stderr}"
    );
    assert_eq!(
        trim_steps(&stderr)?,
        ["local@beta:dev trimming old Git revisions"],
        "{stderr}"
    );
    let stdout = String::from_utf8(result.stdout)?;
    assert!(
        stdout.contains("local@beta:dev: removed 1 revision"),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn prune_reports_skipped_worktrees_once_across_profiles() -> TestResult {
    let workspace = registered_root()?;
    let home = tempfile::tempdir()?;
    for name in ["alpha", "beta"] {
        let project = workspace.path().join(name);
        git(&project, &["init", "-q"])?;
        git(&project, &["add", "."])?;
        git(&project, &["commit", "-qm", "project"])?;
        for tree in ["first", "second"] {
            let path = workspace.path().join(format!("{name}-{tree}"));
            git(
                &project,
                &[
                    "worktree",
                    "add",
                    "--detach",
                    path.to_str().ok_or("fixture path")?,
                ],
            )?;
            std::fs::write(
                path.join("rift.toml"),
                "[providers.history]\nmax_revisions = 'many'\n",
            )?;
        }
    }
    let result = rift(
        workspace.path(),
        home.path(),
        &["index", "prune", "--projects", "--verbose"],
    )?;
    assert!(result.status.success(), "{result:?}");
    let stderr = String::from_utf8(result.stderr)?;
    assert!(
        stderr.contains("3 of 3 checking local@beta:dev"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("skipped 2 worktrees").count(), 2, "{stderr}");
    for name in ["alpha", "beta"] {
        assert_eq!(
            stderr
                .lines()
                .filter(|line| line.contains(&format!("local@{name}"))
                    && line.contains("skipped 2 worktrees"))
                .count(),
            1,
            "{stderr}"
        );
        assert_eq!(
            stderr.matches(&format!("{name}-first")).count()
                + stderr.matches(&format!("{name}-second")).count(),
            1,
            "{stderr}"
        );
        let db = rusqlite::Connection::open_with_flags(
            workspace.path().join(name).join(".rift/metrics"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let mut query = db.prepare("SELECT fields FROM log_records WHERE level='warn' AND operation='history.prune' ORDER BY id")?;
        let rows = query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(rows.len(), 2, "{rows:?}");
        for tree in ["first", "second"] {
            assert!(
                rows.iter()
                    .any(|fields| fields.contains(&format!("{name}-{tree}"))
                        && fields.contains("max_revisions")),
                "{rows:?}"
            );
        }
        assert!(!stderr.contains("max_revisions"), "{stderr}");
    }
    Ok(())
}

#[test]
fn prune_keeps_only_the_checkouts_unless_told_a_count_and_covers_every_served_index() -> TestResult
{
    let workspace = registered_root()?;
    let home = tempfile::tempdir()?;
    let root = workspace.path();
    git(root, &["init", "-q"])?;
    for change in 0..3 {
        std::fs::write(
            root.join("change.rs"),
            format!("pub fn change_{change}() {{}}\n"),
        )?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-qm", &format!("change {change}")])?;
    }
    // The extra keeps its own profiles only as its own repository: inside the root's, the
    // root's configuration decides.
    git(&root.join("beta"), &["init", "-q"])?;
    let synced = rift(root, home.path(), &["index", "sync"])?;
    assert!(synced.status.success(), "{synced:?}");

    let kept = json(&rift(root, home.path(), &["index", "prune", "--json"])?)?;
    assert_eq!(kept["outcome"], "pruned", "{kept}");
    assert_eq!(kept["revisions"], 0, "three kept of three: {kept}");

    let pruned = rift(root, home.path(), &["index", "prune"])?;
    assert!(pruned.status.success(), "{pruned:?}");
    let stderr = String::from_utf8(pruned.stderr)?;
    assert!(
        stderr
            .lines()
            .next()
            .is_some_and(|line| line.contains("🧹 Pruning indexed Git revisions")),
        "the start line comes first: {stderr}"
    );
    assert!(stderr.contains("1 of 1 checking"), "{stderr}");
    let stdout = String::from_utf8(pruned.stdout)?;
    assert!(
        stdout.contains("Removed 0 "),
        "selected history stays: {stdout}"
    );
    let again = json(&rift(root, home.path(), &["index", "prune", "--json"])?)?;
    assert_eq!(again["revisions"], 0, "selected history stays: {again}");

    let projects = json(&rift(
        root,
        home.path(),
        &["index", "prune", "--projects", "--json"],
    )?)?;
    assert_eq!(projects["command"], "index prune");
    assert_eq!(projects["outcome"], "pruned_projects", "{projects}");
    assert_eq!(
        synced_scopes(&projects),
        [
            (None, None, "pruned"),
            (None, Some("dev"), "pruned"),
            (Some("alpha"), None, "pruned"),
            (Some("beta"), None, "pruned"),
            (Some("beta"), Some("dev"), "pruned"),
        ],
        "{projects}"
    );
    assert_eq!(projects["failed"], 0, "{projects}");

    // The settings of a repository whose references were migrated to reftable.
    git(root, &["config", "core.repositoryformatversion", "1"])?;
    git(root, &["config", "extensions.refStorage", "reftable"])?;
    let kept = rift(root, home.path(), &["index", "prune"])?;
    assert!(kept.status.success(), "{kept:?}");
    let stderr = String::from_utf8(kept.stderr)?;
    assert!(stderr.contains("Stored Git revisions stay"), "{stderr}");
    Ok(())
}

/// Waits until the detached sync of the index at `root` published it and ended. Past
/// `deadline`, fails with what the sync wrote to its log.
fn wait_for_detached_sync(root: &Path, home: &Path, deadline: std::time::Instant) -> TestResult {
    loop {
        let info = json(&rift(root, home, &["index", "info", "--json"])?)?;
        if info["projects"][0]["symbols"].is_u64() && info["sync"] == "idle" {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            let log = std::fs::read_to_string(root.join(".rift").join("index-sync.log"));
            return Err(format!("the detached sync never ended: {info}; log: {log:?}").into());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[test]
fn a_detached_sync_indexes_no_more_revisions_than_its_flag_allows() -> TestResult {
    // One deadline for both rounds, ahead of the minute after which nextest ends the test: a
    // sync that failed is reported with its log.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
    for scope in [&[][..], &["--projects"]] {
        let workspace = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let root = workspace.path();
        git(root, &["init", "-q"])?;
        for change in 0..3 {
            std::fs::write(
                root.join("change.rs"),
                format!("pub fn change_{change}() {{}}\n"),
            )?;
            git(root, &["add", "."])?;
            git(root, &["commit", "-qm", &format!("change {change}")])?;
        }

        let detached = ["index", "sync", "--background", "--max-revisions", "1"];
        let launched = rift(root, home.path(), &[&detached, scope].concat())?;
        assert!(launched.status.success(), "{launched:?}");
        wait_for_detached_sync(root, home.path(), deadline)?;

        let synced = json(&rift(root, home.path(), &["index", "sync", "--json"])?)?;
        assert_eq!(
            synced["revisions"], 2,
            "the detached sync indexed one of three, {scope:?}: {synced}"
        );
    }
    Ok(())
}

/// `text` as the CLI reference writes it: the folder of the fixture as `/work` with `/`
/// between the folders below it, the time of each line as `TIME`, each short head as `HEAD`,
/// and the counts and seconds of a build as `BUILT`.
fn as_documented(text: &str, directory: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let folder = printed_path(directory)?;
    let text = text.replace(&folder, "/work").replace("/work\\", "/work/");
    let time = regex::Regex::new(r"^\[rift\]\[\d\d:\d\d:\d\d\]")?;
    let head = regex::Regex::new(r"HEAD [0-9a-f]{8}")?;
    let built = regex::Regex::new(r"\d+ symbols?, \d+ edges?, \d+\.\d s")?;
    let date = regex::Regex::new(r"last active \d{4}-\d\d-\d\d")?;
    Ok(text
        .lines()
        .map(|line| {
            let line = time.replace(line, "[rift][TIME]");
            let line = head.replace_all(&line, "HEAD <head>");
            let line = built.replace_all(&line, "<built>");
            date.replace_all(&line, "last active <date>").into_owned()
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// `--worktree codex-1` indexes a worktree no read named, `info --projects` then lists its
/// index with symbols, and the answer is the specified JSON object, with no other member.
#[test]
fn sync_worktree_indexes_the_named_worktree() -> TestResult {
    let (_directory, main, worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    let codex = worktrees[1].clone();
    let synced = json(&rift(
        &main,
        home.path(),
        &["index", "sync", "--worktree", "codex-1", "--json"],
    )?)?;
    let object = synced.as_object().ok_or("an object")?;
    assert_eq!(
        object.keys().map(String::as_str).collect::<Vec<_>>(),
        ["worktrees", "indexed", "total"],
        "{synced}"
    );
    let row = &synced["worktrees"][0];
    let members = row.as_object().ok_or("a row")?;
    assert_eq!(
        members.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "context",
            "path",
            "branch",
            "head",
            "state",
            "symbols",
            "edges",
            "elapsed_ms"
        ],
        "{synced}"
    );
    assert_eq!(row["context"], "worktree=codex-1", "{synced}");
    assert_eq!(row["state"], "indexed", "{synced}");
    assert_eq!(row["branch"], serde_json::Value::Null, "{synced}");
    assert_eq!(row["path"], printed_path(&codex)?, "{synced}");
    assert_eq!(row["head"].as_str().map(str::len), Some(40), "{synced}");
    assert!(row["symbols"].as_u64().is_some_and(|n| n > 0), "{synced}");
    assert!(row["elapsed_ms"].is_u64(), "{synced}");
    assert_eq!(
        (synced["indexed"].as_u64(), synced["total"].as_u64()),
        (Some(1), Some(4))
    );
    let info = json(&rift(
        &main,
        home.path(),
        &["index", "info", "--projects", "--json"],
    )?)?;
    let row = info["projects"][0]["worktrees"]["items"]
        .as_array()
        .ok_or("rows")?
        .iter()
        .find(|row| row["context"] == "worktree=codex-1")
        .ok_or_else(|| format!("the worktree is listed: {info}"))?;
    assert_eq!(row["state"], "indexed", "{info}");
    Ok(())
}

/// `one worktree`: the opening line, the starting index with the files that differ from it,
/// the built line with the head, and the count.
#[test]
fn sync_worktree_prints_the_lines_of_one_worktree() -> TestResult {
    let (directory, main, _worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    let first = rift(&main, home.path(), &["index", "sync", "--worktree", "."])?;
    assert!(first.status.success(), "{first:?}");
    let output = rift(
        &main,
        home.path(),
        &["index", "sync", "--worktree", "codex-1"],
    )?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        as_documented(&String::from_utf8(output.stderr)?, directory.path())?,
        concat!(
            "[rift][TIME] 📚 Indexing worktree codex-1 of /work/example-project\n",
            "[rift][TIME] 🔍 Starts from the index of worktree ., 0 files differ\n",
            "[rift][TIME] ✅ Worktree codex-1 indexed at HEAD <head>: <built>"
        )
    );
    assert_eq!(
        String::from_utf8(output.stdout)?.trim_end(),
        "Worktrees: 2/4 indexed"
    );
    Ok(())
}

/// `all worktrees`: a worktree indexed at its head with no changed file is skipped, the one
/// whose file changed builds again, and `--full` skips none.
#[test]
fn sync_worktrees_skips_only_the_worktrees_that_match_their_files() -> TestResult {
    let (directory, main, _worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    let first = rift(&main, home.path(), &["index", "sync", "--worktrees"])?;
    assert!(first.status.success(), "{first:?}");
    let stderr = as_documented(&String::from_utf8(first.stderr)?, directory.path())?;
    assert!(
        stderr.starts_with("[rift][TIME] 📚 Indexing 4 worktrees of /work/example-project\n"),
        "{stderr}"
    );
    assert_eq!(
        String::from_utf8(first.stdout)?.trim_end(),
        "Worktrees: 4/4 indexed"
    );
    let second = rift(&main, home.path(), &["index", "sync", "--worktrees"])?;
    assert!(second.status.success(), "{second:?}");
    let stderr = as_documented(&String::from_utf8(second.stderr)?, directory.path())?;
    let skipped = |name: &str| format!("[rift][TIME] ⏭️ Worktree {name} is indexed at HEAD <head>");
    for name in [".", "agent-a", "codex-1", "agent-b"] {
        assert!(stderr.contains(&skipped(name)), "{name}: {stderr}");
    }
    assert!(
        stderr.starts_with(
            "[rift][TIME] 📚 Nothing to do: every selected worktree is indexed already\n"
        ),
        "{stderr}"
    );
    assert_eq!(
        String::from_utf8(second.stdout)?.trim_end(),
        "Worktrees: 4/4 indexed"
    );

    // A changed file leaves the head equal and the index stale: the worktree builds again.
    std::fs::write(
        main.join("lib.rs"),
        "pub fn beacon() {}\npub fn more() {}\n",
    )?;
    let edited = rift(&main, home.path(), &["index", "sync", "--worktrees"])?;
    assert!(edited.status.success(), "{edited:?}");
    let stderr = as_documented(&String::from_utf8(edited.stderr)?, directory.path())?;
    assert!(
        stderr.starts_with(concat!(
            "[rift][TIME] 📚 Indexing worktree . of /work/example-project\n",
            "[rift][TIME] 🔍 Starts from the index of . on disk, 1 file differs\n",
            "[rift][TIME] ✅ Worktree . indexed at HEAD <head>: <built>\n",
        )),
        "{stderr}"
    );
    assert!(!stderr.contains(&skipped(".")), "{stderr}");

    let full = rift(
        &main,
        home.path(),
        &["index", "sync", "--worktrees", "--full"],
    )?;
    assert!(full.status.success(), "{full:?}");
    let stderr = as_documented(&String::from_utf8(full.stderr)?, directory.path())?;
    assert!(
        stderr.starts_with("[rift][TIME] 📚 Indexing 4 worktrees of "),
        "{stderr}"
    );
    assert!(!stderr.contains("⏭️"), "{stderr}");
    assert_eq!(stderr.matches("indexed at HEAD <head>: <built>").count(), 4);
    Ok(())
}

/// `more than 16` and `an older worktree`, with a limit of two: the newest worktrees build,
/// the count carries the star and the note, and an older worktree makes the oldest leave.
#[test]
fn sync_worktrees_beyond_the_limit_prints_the_note_and_the_leaving_worktree() -> TestResult {
    let (directory, main, _worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    std::fs::write(main.join("rift.toml"), "[server]\nworkspaces = 2\n")?;
    let newest = rift(&main, home.path(), &["index", "sync", "--worktrees"])?;
    assert!(newest.status.success(), "{newest:?}");
    let stderr = as_documented(&String::from_utf8(newest.stderr)?, directory.path())?;
    assert!(
        stderr.starts_with(
            "[rift][TIME] 📚 Indexing the 2 newest of 4 worktrees of /work/example-project\n"
        ),
        "{stderr}"
    );
    assert!(
        stderr.ends_with("[rift][TIME] ⚠️ 2 older worktrees are not indexed."),
        "{stderr}"
    );
    let stdout = String::from_utf8(newest.stdout)?;
    let older = stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix("rift index sync --worktree="))
        .ok_or_else(|| format!("the sync hint: {stdout}"))?
        .to_owned();
    assert_eq!(
        stdout,
        format!(
            "Worktrees: 2/4 indexed *\n\n\
             * This server keeps the 2 newest worktrees indexed. Raise the limit in rift.toml by running:\n\n\
             \x20   rift config set server.workspaces 4\n\n\
             \x20 The running server uses the new limit at once. It does not restart.\n\n\
             \x20 Or index a specific worktree by running (the oldest indexed worktree leaves the index):\n\n\
             \x20   rift index sync --worktree={older}\n"
        )
    );
    let again = rift(&main, home.path(), &["index", "sync", "--worktrees"])?;
    assert!(again.status.success(), "{again:?}");
    let stderr = as_documented(&String::from_utf8(again.stderr)?, directory.path())?;
    assert!(
        stderr.starts_with(
            "[rift][TIME] 📚 Nothing to do: every selected worktree is indexed already\n"
        ),
        "{stderr}"
    );
    let output = rift(&main, home.path(), &["index", "sync", "--worktree", &older])?;
    assert!(output.status.success(), "{output:?}");
    let stderr = as_documented(&String::from_utf8(output.stderr)?, directory.path())?;
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 4, "{stderr}");
    assert_eq!(
        lines[0],
        format!("[rift][TIME] 📚 Indexing worktree {older} of /work/example-project")
    );
    let leaver = lines[1]
        .strip_prefix("[rift][TIME] ⏏️ Worktree ")
        .and_then(|rest| {
            rest.strip_suffix(" leaves the index: the oldest of the 2, last active <date>")
        })
        .ok_or_else(|| format!("the leaving line: {stderr}"))?;
    assert!(
        ["agent-a", "codex-1", "agent-b"].contains(&leaver),
        "{leaver}"
    );
    assert!(
        lines[2].starts_with("[rift][TIME] 🔍 Starts from the index of worktree ")
            && lines[2].ends_with(" files differ"),
        "{stderr}"
    );
    assert_eq!(
        lines[3],
        format!("[rift][TIME] ✅ Worktree {older} indexed at HEAD <head>: <built>")
    );
    assert_eq!(
        String::from_utf8(output.stdout)?.trim_end().lines().next(),
        Some("Worktrees: 2/4 indexed *")
    );
    Ok(())
}

/// `unknown worktree`: the refusal names the worktree and lists the available ones, as the
/// reference shows it, with no code and no hint line.
#[test]
fn sync_of_an_unknown_worktree_lists_the_available_ones() -> TestResult {
    let (directory, main, _worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    let refused = rift(
        &main,
        home.path(),
        &["index", "sync", "--worktree", "codex-9"],
    )?;
    assert!(!refused.status.success(), "{refused:?}");
    let stderr = as_documented(&String::from_utf8(refused.stderr)?, directory.path())?;
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines[0],
        "error: there is no worktree codex-9 in /work/example-project. Available worktrees are:"
    );
    let rows: std::collections::BTreeSet<&str> = lines[1..].iter().copied().collect();
    let expected: std::collections::BTreeSet<&str> = [
        "  worktree=.       | /work/example-project | main",
        "  worktree=agent-a | /work/agent-a         | detached",
        "  worktree=codex-1 | /work/codex-1         | detached",
        "  worktree=agent-b | /work/agent-b         | detached",
    ]
    .into();
    assert_eq!(rows, expected, "{stderr}");
    Ok(())
}

/// `--worktree` repeated and `--worktrees` answer one entry per worktree folder.
#[test]
fn sync_worktrees_answers_one_entry_per_worktree() -> TestResult {
    let (_directory, main, worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    let two = json(&rift(
        &main,
        home.path(),
        &[
            "index",
            "sync",
            "--worktree",
            "agent-a",
            "--worktree",
            "codex-1",
            "--json",
        ],
    )?)?;
    let paths: Vec<_> = two["worktrees"]
        .as_array()
        .ok_or("entries")?
        .iter()
        .filter_map(|entry| entry["path"].as_str())
        .collect();
    assert_eq!(
        paths,
        [printed_path(&worktrees[0])?, printed_path(&worktrees[1])?],
        "{two}"
    );
    let newest = json(&rift(
        &main,
        home.path(),
        &["index", "sync", "--worktrees", "--json"],
    )?)?;
    let count = newest["worktrees"].as_array().ok_or("entries")?.len();
    assert_eq!(count, 4, "{newest}");
    assert_eq!(newest["indexed"], 4, "{newest}");
    Ok(())
}

/// The tree uses each project's own receipt, with profiles before worktrees and projects.
#[test]
fn info_tree_plain_worktrees_and_projects() -> TestResult {
    let directory = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = directory.path().join("example-project");
    std::fs::create_dir_all(root.join("docs"))?;
    std::fs::create_dir_all(root.join("web/storybook"))?;
    std::fs::write(
        root.join("rift.toml"),
        "[profiles.docs]\nroot = 'docs'\n[projects]\nweb = 'web'\n",
    )?;
    std::fs::write(
        root.join("web/rift.toml"),
        "[profiles.storybook]\nroot = 'storybook'\n",
    )?;
    let own = indexed_project(&root, 1_000_000, 0, 5)?;
    let docs = indexed_project(&root.join("docs"), 2_000_000, 0, 7)?;
    let web = indexed_project(&root.join("web"), 3_000_000, 0, 11)?;
    let storybook = indexed_project(&root.join("web/storybook"), 4_000_000, 0, 13)?;
    let plain = rift(&root, home.path(), &["index", "info"])?;
    assert!(plain.status.success(), "{plain:?}");
    let text = String::from_utf8(plain.stdout)?;
    let rows: Vec<_> = text
        .lines()
        .filter(|line| line.contains(" | "))
        .map(|line| line.split('|').map(str::trim).collect::<Vec<_>>())
        .collect();
    assert_eq!(rows.len(), 3, "{text}");
    assert_eq!(rows[0][0], "example-project");
    assert_eq!(&rows[0][2..], ["1 MB", "5 symbols", "10 edges"]);
    assert_eq!(rows[1][0], "├─ example-project:docs");
    assert_eq!(&rows[1][2..], ["2 MB", "7 symbols", "14 edges"]);
    assert_eq!(rows[2][0], "└─ web");
    assert!(text.contains("├─ worktrees: 0/0 indexed"), "{text}");
    assert!(
        text.ends_with("List the worktrees: rift index info --worktrees\n"),
        "{text}"
    );
    let positions: Vec<_> = text
        .lines()
        .filter(|line| line.contains('|'))
        .map(|line| {
            line.match_indices('|')
                .map(|(index, _)| console::measure_text_width(&line[..index]))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        positions.windows(2).all(|pair| pair[0] == pair[1]),
        "{text}"
    );

    let expanded = rift(&root, home.path(), &["index", "info", "--projects"])?;
    assert!(expanded.status.success(), "{expanded:?}");
    let text = String::from_utf8(expanded.stdout)?;
    assert!(
        text.contains("Projects: 2. Profiles: 2. Worktrees: 0/0 indexed"),
        "{text}"
    );
    assert!(text.contains("   ├─ web:storybook"), "{text}");
    assert!(text.contains("   └─ worktrees: 0/0 indexed"), "{text}");
    let info = json(&rift(
        &root,
        home.path(),
        &["index", "info", "--projects", "--json"],
    )?)?;
    assert_eq!(
        info.as_object()
            .ok_or("info object")?
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["bytes", "shared_repository_bytes", "sync", "projects"]
    );
    assert_eq!(info["bytes"], own + docs + web + storybook, "{info}");
    assert_eq!(info["shared_repository_bytes"], 0, "{info}");
    assert_eq!(info["sync"], "idle", "{info}");
    let project = &info["projects"][0];
    assert_eq!(project["name"], "example-project");
    assert_eq!(project["bytes"], own);
    assert_eq!(project["profiles"][0]["name"], "docs");
    assert_eq!(project["profiles"][0]["bytes"], docs);
    assert_eq!(project["projects"][0]["name"], "web");
    assert_eq!(project["projects"][0]["kind"], "project");
    assert_eq!(project["projects"][0]["bytes"], web);
    assert_eq!(project["projects"][0]["profiles"][0]["name"], "storybook");
    Ok(())
}

/// Receipts remain readable after the server stops, including progress and an older HEAD.
#[test]
fn info_tree_reads_stored_worktree_states_and_older_head() -> TestResult {
    use rift_mcp::index_management::{self, WorktreeState};
    let (_directory, main, worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    std::fs::write(main.join("rift.toml"), "[server]\nworkspaces = 2\n")?;
    let states = index_management::worktree_states(&main)?;
    for entry in &states {
        let state = match entry.name.as_deref() {
            None | Some("agent-a") => WorktreeState::Indexed {
                head: entry.head.clone().ok_or("HEAD")?,
                indexed_at: 1,
                tree: None,
                symbols: 5,
                edges: 10,
            },
            Some("codex-1") => WorktreeState::Indexing { percent: 40 },
            _ => WorktreeState::Queued,
        };
        index_management::set_worktree_state(&main, (entry.name.as_deref(), entry.created), state)?;
        indexed_project(&entry.root, 1_000_000, 0, 5)?;
    }
    let plain = String::from_utf8(rift(&main, home.path(), &["index", "info"])?.stdout)?;
    assert!(plain.contains("worktrees: 2/4 indexed"), "{plain}");
    let output = rift(&main, home.path(), &["index", "info", "--worktrees"])?;
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout)?;
    for context in ["worktree=.", "worktree=agent-a", "worktree=codex-1"] {
        assert!(text.contains(context), "{text}");
    }
    assert!(text.contains("indexing 40%"), "{text}");
    assert!(text.contains("queued"), "{text}");
    let info = json(&rift(
        &main,
        home.path(),
        &["index", "info", "--worktrees", "--json"],
    )?)?;
    let trees = &info["projects"][0]["worktrees"];
    assert_eq!(trees["indexed"], 2);
    assert_eq!(trees["total"], 4);
    let items = trees["items"].as_array().ok_or("worktrees")?;
    assert_eq!(items[0]["context"], "worktree=.");
    let codex = items
        .iter()
        .find(|row| row["context"] == "worktree=codex-1")
        .ok_or("codex")?;
    assert_eq!(codex["state"], "indexing");
    assert_eq!(codex["progress"], 0.4);
    assert_eq!(codex["path"], printed_path(&worktrees[1])?);
    assert_eq!(codex["head"].as_str().map(str::len), Some(40));
    let older = states
        .iter()
        .find(|entry| entry.name.as_deref() == Some("agent-b"))
        .ok_or("older worktree")?;
    index_management::set_worktree_state(
        &main,
        (older.name.as_deref(), older.created),
        WorktreeState::NotIndexed,
    )?;
    let text =
        String::from_utf8(rift(&main, home.path(), &["index", "info", "--worktrees"])?.stdout)?;
    assert!(text.contains("not indexed *"), "{text}");
    assert!(
        text.contains("the number server.workspaces sets in rift.toml"),
        "{text}"
    );
    assert!(
        text.contains("rift index sync --worktree=agent-b"),
        "{text}"
    );
    assert!(
        text.contains("rift config set server.workspaces 4"),
        "{text}"
    );
    let agent = states
        .iter()
        .find(|entry| entry.name.as_deref() == Some("agent-a"))
        .ok_or("agent")?;
    let old = agent.head.as_ref().ok_or("HEAD")?;
    std::fs::write(agent.root.join("next.rs"), "pub fn next() {}")?;
    git(&agent.root, &["add", "next.rs"])?;
    git(&agent.root, &["commit", "-qm", "add source"])?;
    let text =
        String::from_utf8(rift(&main, home.path(), &["index", "info", "--worktrees"])?.stdout)?;
    assert!(
        text.contains(&format!("indexed at {} *", &old[..8])),
        "{text}"
    );
    assert!(text.contains("HEAD moved after the last index"), "{text}");
    assert!(
        text.contains("rift index sync --worktree=agent-a"),
        "{text}"
    );
    Ok(())
}

#[test]
fn info_tree_counts_shared_index_once_and_keeps_submodules_inside() -> TestResult {
    let directory = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = directory.path().join("example-project");
    let origin = directory.path().join("parser");
    std::fs::create_dir_all(&root)?;
    std::fs::create_dir_all(&origin)?;
    for folder in [&root, &origin] {
        git(folder, &["init", "-q"])?;
        std::fs::write(folder.join("lib.rs"), "pub fn beacon() {}")?;
        git(folder, &["add", "."])?;
        git(folder, &["commit", "-qm", "add source"])?;
    }
    git(
        &root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            origin.to_str().ok_or("path")?,
            "vendor/parser",
        ],
    )?;
    std::fs::create_dir_all(root.join("docs"))?;
    std::fs::write(root.join("rift.toml"), "[profiles.docs]\nroot = 'docs'\n")?;
    std::fs::create_dir_all(root.join(".git/.rift"))?;
    std::fs::write(root.join(".git/.rift/index"), vec![0_u8; 2_000_000])?;
    let own = indexed_project(&root, 100, 0, 5)?;
    let docs = indexed_project(&root.join("docs"), 200, 0, 7)?;
    let parser = indexed_project(&root.join("vendor/parser"), 300, 0, 11)?;
    let info = json(&rift(
        &root,
        home.path(),
        &["index", "info", "--projects", "--json"],
    )?)?;
    assert_eq!(info["bytes"], own + docs + parser + 2_000_000, "{info}");
    assert_eq!(info["shared_repository_bytes"], 2_000_000);
    assert_eq!(info["projects"][0]["bytes"], own);
    assert_eq!(info["projects"][0]["profiles"][0]["bytes"], docs);
    assert_eq!(info["projects"][0]["projects"][0]["kind"], "submodule");
    let text =
        String::from_utf8(rift(&root, home.path(), &["index", "info", "--projects"])?.stdout)?;
    assert!(text.contains("└─ vendor/parser"), "{text}");
    assert!(text.contains("a submodule: checked out in each worktree of example-project, so it has no worktree list of its own"), "{text}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn info_tree_reads_current_folder_and_live_project_counts_once() -> TestResult {
    use axum::{Router, routing::get};
    use rift_protocol::lock::{ProductIdentity, ServerLock};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let directory = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = directory.path().join("example-project");
    std::fs::create_dir_all(root.join("web/inner"))?;
    git(&root, &["init", "-q"])?;
    git(&root.join("web"), &["init", "-q"])?;
    std::fs::write(root.join("rift.toml"), "[projects]\nweb = 'web'\n")?;
    indexed_project(&root, 100, 0, 5)?;
    indexed_project(&root.join("web"), 100, 0, 7)?;
    let reads = Arc::new(AtomicUsize::new(0));
    let requested = Arc::clone(&reads);
    let router = Router::new().route(
        "/api/status",
        get(move || {
            requested.fetch_add(1, Ordering::SeqCst);
            std::future::ready((
                [("content-type", "application/json")],
                serde_json::json!({
                    "tasks": {"running": 1, "idle": 1}, "memory_bytes": null,
                    "memory_limit_bytes": rift_protocol::configuration::ServerConfiguration::default().limits.memory.bytes(),
                    "index": {"indexing": true, "prepared": 3, "total": 10,
                              "symbols": 48_210, "edges": 9_312}
                })
                .to_string(),
            ))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let guard = rift_mcp::claim(&root.join("web/.git"))?;
    guard.publish(&ServerLock {
        pid: std::process::id(),
        port,
        token: "s".repeat(43),
        identity: ProductIdentity {
            version: "0.0.1".to_owned(),
        },
        root: None,
        namespace: None,
        server: rift_protocol::configuration::ServerConfiguration::default(),
    })?;
    let info = json(&rift(&root, home.path(), &["index", "info", "--json"])?)?;
    assert_eq!(info["sync"], "indexing", "{info}");
    assert_eq!(info["projects"][0]["symbols"], 5, "{info}");
    assert_eq!(
        info["projects"][0]["projects"][0]["symbols"], 48_210,
        "{info}"
    );
    assert_eq!(info["projects"][0]["projects"][0]["edges"], 9_312, "{info}");
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    let info = json(&rift(
        &root.join("web/inner"),
        home.path(),
        &["index", "info", "--json"],
    )?)?;
    assert_eq!(info["projects"][0]["name"], "web", "{info}");
    assert_eq!(
        info["projects"][0]["path"],
        printed_path(&root.join("web"))?
    );
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    server.abort();
    Ok(())
}

/// A worktree removed with `git worktree remove` leaves every list at once, and `rift index
/// prune` deletes the state it stored.
#[test]
fn a_removed_worktree_leaves_info_and_prune_deletes_its_state() -> TestResult {
    use rift_mcp::index_management::{self, WorktreeState};
    let (_directory, main, worktrees) = repository_with_worktrees()?;
    let home = tempfile::tempdir()?;
    let states = index_management::worktree_states(&main)?;
    let codex = states
        .iter()
        .find(|entry| entry.name.as_deref() == Some("codex-1"))
        .ok_or("codex-1")?;
    index_management::set_worktree_state(
        &main,
        (codex.name.as_deref(), codex.created),
        WorktreeState::Queued,
    )?;
    let synced = rift(
        &main,
        home.path(),
        &["index", "sync", "--worktree", "codex-1"],
    )?;
    assert!(synced.status.success(), "{synced:?}");
    let views = || -> Result<i64, Box<dyn std::error::Error>> {
        let database = rift_index::DatabaseName::Index.path(&main.join(".git/.rift"));
        let connection = rusqlite::Connection::open_with_flags(
            database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(connection.query_row(
            "SELECT COUNT(DISTINCT registration) FROM repo_views",
            [],
            |row| row.get(0),
        )?)
    };
    let store = rift_mcp::workspace_state_directory(
        &worktrees[1],
        &rift_protocol::identity::SymbolNamespace::Local,
    )?;
    assert!(store.starts_with(main.canonicalize()?.join(".git/.rift/linked")));
    assert!(store.join("index-counts.json").is_file(), "{store:?}");
    let views_before = views()?;
    assert!(views_before >= 1, "the sync stored a checkout view");
    let records = main.join(".git/.rift/worktree-state");
    let record = records.join("linked-codex-1.json");
    assert!(record.exists(), "the state is stored: {record:?}");
    let before =
        String::from_utf8(rift(&main, home.path(), &["index", "info", "--worktrees"])?.stdout)?;
    assert!(before.contains("worktree=codex-1"), "{before}");

    git(
        &main,
        &[
            "worktree",
            "remove",
            "--force",
            worktrees[1].to_str().ok_or("UTF-8")?,
        ],
    )?;
    let after =
        String::from_utf8(rift(&main, home.path(), &["index", "info", "--worktrees"])?.stdout)?;
    assert!(!after.contains("codex-1"), "{after}");
    assert!(after.contains("worktrees: 0/3 indexed"), "{after}");

    let pruned = rift(&main, home.path(), &["index", "prune"])?;
    assert!(pruned.status.success(), "{pruned:?}");
    assert!(
        !record.exists(),
        "prune deletes the removed worktree's state"
    );
    assert!(!store.exists(), "prune left the linked store at {store:?}");
    assert!(
        views()? < views_before,
        "prune deletes the removed worktree's index views"
    );
    Ok(())
}

#[test]
fn prune_counts_outdated_projections_before_freeing_space() -> TestResult {
    let directory = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = directory.path();
    git(root, &["init", "-q"])?;
    git(root, &["commit", "--allow-empty", "-qm", "initial"])?;
    let folder = root.join(".git/.rift");
    std::fs::create_dir_all(&folder)?;
    let path = folder.join("index");
    drop(rift_index::WorkspaceContentCache::default().for_workspace(root)?);
    let db = rusqlite::Connection::open(path)?;
    db.execute_batch(
        "INSERT INTO repo_scopes VALUES(x'01','previous');
         INSERT INTO repo_generations(id,scope,revision) VALUES(1,x'01','outdated');
         INSERT INTO repo_views(scope,registration,generation) VALUES(x'01',zeroblob(16),1);
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<1025)
         INSERT INTO repo_lexical_projections SELECT i,printf('file%d.rs',i),0,0,0,0 FROM n;
         INSERT INTO repo_payloads SELECT path,x'00' FROM repo_lexical_projections;
         INSERT INTO repo_paths(generation,path,source,executable,lexical)
            SELECT 1,path,path,0,id FROM repo_lexical_projections;",
    )?;
    let result = rift(root, home.path(), &["index", "prune"])?;
    assert!(result.status.success(), "{result:?}");
    let stderr = String::from_utf8(result.stderr)?;
    let counts = stderr
        .lines()
        .filter(|line| line.contains("removing outdated index data") && line.contains(" of 1,025"))
        .collect::<Vec<_>>();
    assert!(counts.len() >= 2, "{stderr}");
    assert!(
        counts
            .first()
            .is_some_and(|line| line.contains("64 of 1,025")),
        "{stderr}"
    );
    let complete = stderr
        .find("removing outdated index data 1,025 of 1,025")
        .ok_or("missing final count")?;
    assert!(
        complete
            < stderr
                .find("freeing disk space")
                .ok_or("missing reclamation")?
    );
    Ok(())
}
