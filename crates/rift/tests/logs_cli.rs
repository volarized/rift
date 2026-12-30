//! Reads persisted server diagnostics through `rift server logs`.
//!
//! Cases drive the compiled CLI against serving and stopped workspaces.

use crate::harness;

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use harness::{
    FailureWindow, LIBRARY, RelayedStderr, StopOnDrop, TestResult, await_workspace_ready,
    laid_out_workspace, proxied_call, proxy_client, require_success, run_rift, within, workspace,
};
use rift_mcp::{PRESENCE_POLL_INTERVAL, ServerPresence};
use rift_protocol::lock::SERVER_LOCK_FILE_NAME;
use rift_tracing::{LogQuery, LogRecord, LogStore};
use rmcp::model::ReadResourceRequestParams;

/// Longest one case waits for persisted records, including CLI reads.
const RECORDED_WAIT_MAX: Duration = Duration::from_secs(15);
/// Polls one case spends waiting for the follower to print a record.
const RECORD_ATTEMPTS: u32 = 40;
/// Wall-clock span between two reads, or two polls of the follower's transcript.
const RECORD_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// The sentence a workspace with no recorded diagnostics prints on stderr.
const NOTHING_RECORDED: &str = "no server diagnostics recorded for this workspace yet";

/// Reads persisted records through the CLI until the store answers a non-empty set.
///
/// The wall-clock bound includes every command and poll interval.
async fn recorded(root: &Path, filters: &[&str]) -> TestResult<Vec<String>> {
    let deadline = tokio::time::Instant::now() + RECORDED_WAIT_MAX;
    let arguments: Vec<&str> = ["server", "logs"]
        .into_iter()
        .chain(filters.iter().copied())
        .collect();
    loop {
        let output = tokio::time::timeout_at(deadline, run_rift(root, &arguments)).await??;
        require_success(&output, "rift server logs")?;
        let lines = printed_lines(&output);
        if !lines.is_empty() {
            return Ok(lines);
        }
        if tokio::time::Instant::now() + RECORD_POLL_INTERVAL >= deadline {
            return Err(format!(
                "no recorded diagnostics within {RECORDED_WAIT_MAX:?}: {output:?}"
            )
            .into());
        }
        tokio::time::sleep(RECORD_POLL_INTERVAL).await;
    }
}

/// The record lines one run printed on stdout, without the blank lines between groups.
fn printed_lines(output: &std::process::Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Polls `transcript` for `needle`, bounded by [`RECORD_ATTEMPTS`] reads.
///
/// The follower writes as it prints, so a read that has not seen the line yet
/// only means the record has not landed; the bound is the test's, so a
/// follower that prints nothing fails here rather than hanging.
async fn awaited(transcript: &std::path::Path, needle: &str) -> bool {
    for _attempt in 0..RECORD_ATTEMPTS {
        let seen = std::fs::read_to_string(transcript).is_ok_and(|text| text.contains(needle));
        if seen {
            return true;
        }
        tokio::time::sleep(RECORD_POLL_INTERVAL).await;
    }
    false
}

#[tokio::test]
async fn the_proxy_omits_log_resources_and_refuses_their_reads() -> TestResult {
    let directory = workspace()?;
    let _stop = StopOnDrop::new(directory.path());
    let failure_window = FailureWindow::begin(directory.path());
    let client = proxy_client(directory.path()).await?;
    let listed = within("resources/list", client.list_resources(None)).await??;
    assert!(
        listed
            .resources
            .iter()
            .all(|resource| !resource.uri.starts_with("rift://logs"))
    );
    let templates = within(
        "resources/templates/list",
        client.list_resource_templates(None),
    )
    .await??;
    assert!(
        templates
            .resource_templates
            .iter()
            .all(|template| !template.uri_template.starts_with("rift://logs"))
    );
    for uri in [
        "rift://logs",
        "rift://logs/level/error",
        "rift://logs/component/mcp",
    ] {
        let error = within(
            "removed resource",
            client.read_resource(ReadResourceRequestParams::new(uri)),
        )
        .await?
        .expect_err("removed log resources must refuse");
        let rmcp::ServiceError::McpError(error) = error else {
            return Err(format!("removed resource returned a transport error: {error:?}").into());
        };
        // The proxy reads the workspace server on revision 2026-07-28, which answers an
        // unknown resource with -32602, and forwards the code unchanged.
        assert_eq!(
            error.code,
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "{error:?}"
        );
    }
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn a_served_workspace_records_its_own_startup() -> TestResult {
    let directory = workspace()?;
    let _stop = StopOnDrop::new(directory.path());
    let failure_window = FailureWindow::begin(directory.path());
    let client = proxy_client(directory.path()).await?;
    // One call proves the server is serving, so the records it wrote exist to be read.
    within("a search", client.list_tools(None)).await??;

    let records = recorded(directory.path(), &[]).await?;

    assert!(
        records
            .iter()
            .any(|record| record.contains("component=mcp") || record.contains("component=index")),
        "{records:?}"
    );
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn a_component_filter_returns_only_that_component() -> TestResult {
    let directory = workspace()?;
    let _stop = StopOnDrop::new(directory.path());
    let failure_window = FailureWindow::begin(directory.path());
    let client = proxy_client(directory.path()).await?;
    within("a tool listing", client.list_tools(None)).await??;

    let records = recorded(directory.path(), &["--component", "mcp"]).await?;

    for record in &records {
        assert!(record.contains("component=mcp"), "{records:?}");
    }
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn the_logs_command_reads_the_linked_checkout_store() -> TestResult {
    let directory = tempfile::tempdir()?;
    let main = directory.path().join("main");
    std::fs::create_dir(&main)?;
    rift_history::fixture::init(&main);
    std::fs::write(main.join("lib.rs"), "pub fn example() {}\n")?;
    rift_history::fixture::commit_all(&main, "add source");
    let linked = directory.path().join("agent-a");
    rift_history::fixture::git(
        &main,
        &[
            "worktree",
            "add",
            "--detach",
            linked.to_str().ok_or("temporary path is UTF-8")?,
            "HEAD",
        ],
    );
    let storage = rift_mcp::WorkspaceStorage::open(&linked).await?;
    let store = storage.logs();
    let folder = if cfg!(windows) {
        main.join(".git/.rift/linked-logs")
    } else {
        linked.join(".rift")
    };
    assert!(
        store
            .path()
            .canonicalize()?
            .starts_with(folder.canonicalize()?)
    );
    let message = "linked workspace ready";
    store
        .append(
            [LogRecord::new(
                1,
                "info",
                "rift",
                "index",
                "index.build",
                message,
                "{}",
            )],
            1_000,
        )
        .await?;
    let printed = run_rift(&linked, &["server", "logs"]).await?;
    require_success(&printed, "linked worktree logs")?;
    assert!(
        printed_lines(&printed)
            .iter()
            .any(|line| line.ends_with(message))
    );
    store
        .close(tokio::time::Instant::now() + RECORDED_WAIT_MAX)
        .await?;
    Ok(())
}

#[tokio::test]
async fn the_logs_command_prints_and_tails_records_in_store_order() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    std::fs::write(root.join("rift.toml"), "")?;
    let state = root.join(".rift");
    std::fs::create_dir(&state)?;
    let store = LogStore::open(&state.join("metrics"), None).await?;
    let appended = [
        (3, "first written"),
        (1, "second written"),
        (2, "last written"),
    ];
    store
        .append(
            appended.map(|(stamp, message)| {
                LogRecord::new(stamp, "info", "rift", "index", "index.build", message, "{}")
            }),
            1_000,
        )
        .await?;
    let stored = store
        .reader()
        .connect()?
        .following(&LogQuery::newest(appended.len()))?;
    store
        .close(tokio::time::Instant::now() + RECORDED_WAIT_MAX)
        .await?;
    assert_eq!(
        stored
            .iter()
            .map(|stored| (stored.record().recorded_at_ms(), stored.record().message()))
            .collect::<Vec<_>>(),
        appended
    );

    let printed = run_rift(root, &["server", "logs"]).await?;

    require_success(&printed, "rift server logs")?;
    let lines = printed_lines(&printed);
    assert_eq!(lines.len(), stored.len());
    for (line, stored) in lines.iter().zip(&stored) {
        let record = stored.record();
        let stamp = format!("1970-01-01 00:00:00.{:03}Z", record.recorded_at_ms());
        assert_eq!(harness::printed_timestamp(line), Some(stamp.as_str()));
        assert!(line.ends_with(record.message()), "{line:?}");
    }

    let tailed = run_rift(root, &["server", "logs", "--tail", "2", "--json"]).await?;
    require_success(&tailed, "rift server logs --tail 2 --json")?;
    let tail: Vec<serde_json::Value> = std::str::from_utf8(&tailed.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(tail.len(), 2);
    for (printed, stored) in tail.iter().zip(&stored[1..]) {
        let record = stored.record();
        assert_eq!(printed["message"], record.message());
        assert_eq!(
            printed["recorded_at"],
            format!("1970-01-01T00:00:00.{:03}Z", record.recorded_at_ms())
        );
    }
    Ok(())
}

#[tokio::test]
async fn the_logs_command_honors_its_tail_and_level() -> TestResult {
    let directory = workspace()?;
    let _stop = StopOnDrop::new(directory.path());
    let failure_window = FailureWindow::begin(directory.path());
    let client = proxy_client(directory.path()).await?;
    within("a tool listing", client.list_tools(None)).await??;
    recorded(directory.path(), &[]).await?;

    let tailed = run_rift(directory.path(), &["server", "logs", "--tail", "1"]).await?;
    let failures = run_rift(directory.path(), &["server", "logs", "--level", "error"]).await?;

    require_success(&tailed, "rift server logs --tail 1")?;
    require_success(&failures, "rift server logs --level error")?;
    assert_eq!(printed_lines(&tailed).len(), 1);
    for line in printed_lines(&failures) {
        assert_eq!(line.split_whitespace().nth(2), Some("ERROR"), "{line:?}");
    }
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

/// The lifecycle records a failure window reads, which an inherited `RUST_LOG` must not
/// filter out of the store.
const LIFECYCLE_RECORDS: [&str; 2] = ["MCP server ready", "MCP server stopped"];

/// An inherited `RUST_LOG=warn` narrows a server's stderr and leaves its store alone: the
/// store records under `[logs] capture`, so the lifecycle records a window reads are kept
/// while stderr carries warnings alone (#479). Replays the inherited filter of the
/// tracing plan's failure list.
#[test]
fn an_inherited_warn_filter_leaves_the_lifecycle_records_in_the_store() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _stop = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    // How long each command ran, so a store missing its stop records shows whether the
    // stop ran to its deadline.
    let mut commands = Vec::new();
    for arguments in [["server", "start"], ["server", "stop"]] {
        let mut command = std::process::Command::new(harness::rift_binary());
        let started = std::time::Instant::now();
        let output = harness::with_child_log_variables(&mut command)
            .env("RUST_LOG", "warn")
            .args(arguments)
            .current_dir(root)
            .stdin(std::process::Stdio::null())
            .output()?;
        commands.push(format!(
            "rift {} exited {:?} after {} ms",
            arguments.join(" "),
            output.status,
            started.elapsed().as_millis()
        ));
        require_success(&output, &format!("rift {}", arguments.join(" ")))?;
    }

    let mut command = std::process::Command::new(harness::rift_binary());
    let printed = harness::with_child_log_variables(&mut command)
        .args(["server", "logs"])
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .output()?;

    require_success(&printed, "rift server logs")?;
    let lines = printed_lines(&printed);
    for lifecycle in LIFECYCLE_RECORDS {
        assert!(
            lines.iter().any(|line| line.contains(lifecycle)),
            "the store keeps {lifecycle:?}: {lines:?}; {}",
            commands.join("; ")
        );
    }
    let stderr = std::fs::read_to_string(rift_mcp::stderr_file_path(root))?;
    assert!(
        !stderr.lines().any(|line| line.contains(" INFO ")),
        "the inherited filter keeps information records off stderr: {}",
        harness::bounded_tail(&stderr)
    );
    failure_window.passed();
    Ok(())
}

/// A stop publishes the table of operations in flight as it begins, and the store keeps
/// it: the stop half of the held write replay of the tracing plan's failure list. Which
/// operations are open when the stop lands depends on the server's background work, so
/// the case asserts the record and its fields, not its entries.
#[test]
fn a_stop_records_the_operations_still_in_flight() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _stop = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    for arguments in [["server", "start"], ["server", "stop"]] {
        let mut command = std::process::Command::new(harness::rift_binary());
        let output = harness::with_child_log_variables(&mut command)
            .args(arguments)
            .current_dir(root)
            .stdin(std::process::Stdio::null())
            .output()?;
        require_success(&output, &format!("rift {}", arguments.join(" ")))?;
    }

    let mut command = std::process::Command::new(harness::rift_binary());
    let printed = harness::with_child_log_variables(&mut command)
        .args(["server", "logs"])
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .output()?;

    require_success(&printed, "rift server logs")?;
    let lines = printed_lines(&printed);
    let published: Vec<&String> = lines
        .iter()
        .filter(|line| line.contains("operations in flight") && line.contains("reason=stop"))
        .collect();
    assert_eq!(published.len(), 1, "one table at the stop: {lines:?}");
    for field in ["in_flight=", "left_out=", "untracked=", "operations=["] {
        assert!(published[0].contains(field), "{field} in {}", published[0]);
    }
    failure_window.passed();
    Ok(())
}

/// `search.timeouts.database` of the case that holds the index database's write lock: past
/// [`RECORDED_WAIT_MAX`], so a log read that waited on that lock would outlast its bound.
const HELD_INDEX_BUSY_TIMEOUT: &str = "30s";

/// An index write lock leaves CLI log reads available under their existing bound.
///
/// The fixture keeps `search.timeouts.database` longer than the log-read bound.
#[tokio::test]
async fn a_held_index_write_lock_delays_no_log_read() -> TestResult {
    let directory = harness::laid_out_workspace(
        &[("lib.rs", harness::LIBRARY)],
        &format!(
            "{}[search]\ntimeouts.database = \"{HELD_INDEX_BUSY_TIMEOUT}\"\n",
            harness::assigned_port_key()?
        ),
    )?;
    let root = directory.path();
    let _stop = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    let client = proxy_client(root).await?;
    within("a tool listing", client.list_tools(None)).await??;
    recorded(root, &[]).await?;
    let holder = rusqlite::Connection::open(root.join(".rift").join("index"))?;
    holder.busy_timeout(RECORDED_WAIT_MAX)?;
    holder.execute_batch("BEGIN IMMEDIATE")?;

    let printed = tokio::time::timeout(
        RECORDED_WAIT_MAX,
        run_rift(root, &["server", "logs", "--tail", "5"]),
    )
    .await
    .map_err(|_elapsed| "rift server logs waited past its bound")??;
    let still_held = !holder.is_autocommit();
    holder.execute_batch("ROLLBACK")?;
    drop(holder);

    assert!(
        still_held,
        "the index write lock stayed held through the CLI read"
    );
    require_success(&printed, "rift server logs")?;
    assert!(!printed_lines(&printed).is_empty(), "{printed:?}");
    client.cancel().await?;
    failure_window.passed();
    Ok(())
}

#[tokio::test]
async fn an_unrecorded_workspace_says_so_and_creates_no_state() -> TestResult {
    let directory = tempfile::tempdir()?;

    let printed = run_rift(directory.path(), &["server", "logs"]).await?;

    require_success(&printed, "rift server logs without a recorded database")?;
    assert!(printed.stdout.is_empty(), "{:?}", printed.stdout);
    let reported = String::from_utf8_lossy(&printed.stderr);
    assert!(reported.contains(NOTHING_RECORDED), "{reported}");
    assert!(reported.contains("rift server start"), "{reported}");
    assert!(
        !directory.path().join(".rift").exists(),
        "a logs read never creates the state directory"
    );
    Ok(())
}

#[tokio::test]
async fn a_followed_read_prints_a_record_the_server_writes_later() -> TestResult {
    let directory = workspace()?;
    let _stop = StopOnDrop::new(directory.path());
    let failure_window = FailureWindow::begin(directory.path());
    let client = proxy_client(directory.path()).await?;
    within("a tool listing", client.list_tools(None)).await??;
    recorded(directory.path(), &[]).await?;
    let output = tempfile::tempdir()?;
    let transcript = output.path().join("followed.txt");
    let mut command = std::process::Command::new(harness::rift_binary());
    let mut child = harness::with_child_log_variables(&mut command)
        .args(["server", "logs", "--follow"])
        .current_dir(directory.path())
        .stdin(std::process::Stdio::null())
        .stdout(std::fs::File::create(&transcript)?)
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let started = awaited(&transcript, "MCP server ready").await;

    // The serving process records its own stop before the drain writes what is
    // left and the process exits, so this is a record that lands after the
    // follower printed everything the store already held.
    let stopped = run_rift(directory.path(), &["server", "stop"]).await;
    let followed = awaited(&transcript, "MCP server stopped").await;

    child.kill()?;
    child.wait()?;
    let _ = client.cancel().await;
    require_success(&stopped?, "rift server stop")?;
    assert!(
        started,
        "the follower must print the set the store already held"
    );
    assert!(
        followed,
        "the follower must print the record the server wrote after it started"
    );
    failure_window.passed();
    Ok(())
}

/// When a foreground start that neither serves nor exits is reported as hung, before the
/// runner ends the test without its state. No measure of speed.
const REPOSITORY_START_HUNG: Duration = Duration::from_secs(45);
/// Longest a repository foreground stop may take, the `rift server stop` command and the
/// process exit included: the server's own stop keeps four seconds of it.
const REPOSITORY_STOP_MAX: Duration = Duration::from_secs(5);

/// The foreground repository server one case started; killed if the case ends first.
struct RepositoryForeground(Child);

impl Drop for RepositoryForeground {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs one Git command in `root` under a fixed identity, unsigned.
fn fixture_git(root: &Path, arguments: &[&str]) -> TestResult {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Rift fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@rift.test")
        .env("GIT_COMMITTER_NAME", "Rift fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@rift.test")
        .output()?;
    require_success(&output, "repository fixture Git command")
}

/// Starts `rift server start --foreground` in `root` and waits until its
/// election document names it; answers the child and its relayed stderr. The wait ends
/// with the document or with the child's exit; a child that does neither within
/// [`REPOSITORY_START_HUNG`] is reported with the state of its folder.
async fn repository_foreground(
    root: &Path,
    state_directory: &Path,
) -> TestResult<(RepositoryForeground, RelayedStderr)> {
    let mut command = Command::new(harness::rift_binary());
    let mut child = RepositoryForeground(
        harness::with_child_log_variables(&mut command)
            .args(["server", "start", "--foreground"])
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let stderr = harness::relayed_child_stderr(&mut child.0, "rift server start --foreground")?;
    let published = state_directory.join(SERVER_LOCK_FILE_NAME);
    let hung = tokio::time::Instant::now() + REPOSITORY_START_HUNG;
    loop {
        if child.0.try_wait()?.is_some() {
            return Err(format!(
                "the repository server exited before serving: {}",
                stderr.snapshot()
            )
            .into());
        }
        // A probe's shared election lock can block the child's exclusive claim.
        // This fresh fixture publishes its document only after the child holds the election.
        if published.is_file()
            && let ServerPresence::Serving(lock) = rift_mcp::probe_state_directory(state_directory)
            && lock.pid == child.0.id()
        {
            return Ok((child, stderr));
        }
        if tokio::time::Instant::now() >= hung {
            return Err(format!(
                "the repository server neither served nor exited in {}: {:?}; stderr: {}",
                state_directory.display(),
                rift_mcp::probe_state_directory(state_directory),
                stderr.snapshot()
            )
            .into());
        }
        tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
    }
}

/// Stops the repository server through `rift server stop` in `root` and
/// waits for a clean exit, both within [`REPOSITORY_STOP_MAX`].
async fn stop_repository_foreground(root: &Path, child: &mut RepositoryForeground) -> TestResult {
    let deadline = tokio::time::Instant::now() + REPOSITORY_STOP_MAX;
    let stopped = tokio::time::timeout_at(deadline, run_rift(root, &["server", "stop"])).await??;
    require_success(&stopped, "repository foreground stop")?;
    loop {
        if let Some(status) = child.0.try_wait()? {
            harness::record_exit(child.0.id(), status);
            assert!(
                status.success(),
                "the repository server exits cleanly: {status:?}"
            );
            return Ok(());
        }
        if tokio::time::Instant::now() + PRESENCE_POLL_INTERVAL >= deadline {
            return Err(format!(
                "the repository server outlived its stop by {REPOSITORY_STOP_MAX:?}; the stop \
                 printed {:?} and {:?}",
                String::from_utf8_lossy(&stopped.stdout),
                String::from_utf8_lossy(&stopped.stderr),
            )
            .into());
        }
        tokio::time::sleep(PRESENCE_POLL_INTERVAL).await;
    }
}

async fn repository_beacon(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> TestResult {
    use rift_protocol::query::{QueryAnswer, RdfTerm};
    let answer = proxied_call(
        client,
        "search",
        &serde_json::json!({"query":r#"
        SELECT ?symbol ?name ?kind ?language ?revision ?start ?end ?source {
          ?symbol a :Symbol; :name "beacon"; :name ?name; :kind ?kind;
            :language ?language; :revision ?revision .
          ?syntax_element :of ?symbol; :index 0; :source ?source;
            :range [ :unit <rift://source?namespace=local&path=lib.rs>; :start ?start; :end ?end ] .
          FILTER(?language = "rust")
        }
    "#}),
    )
    .await?;
    let QueryAnswer::Bindings { bindings, .. } = serde_json::from_value(answer["answer"].clone())?
    else {
        return Err("captured declaration SELECT bindings".into());
    };
    assert_eq!(bindings.len(), 1, "one exact fixture seed: {answer}");
    let row = &bindings[0];
    let Some(RdfTerm::Iri { value: identity }) = row.get("symbol") else {
        return Err("captured canonical identity".into());
    };
    let parsed = rift_protocol::identity::SymbolAddress::parse(identity)?;
    assert_eq!(parsed.as_str(), identity.as_str());
    assert_eq!(parsed.language().name, "rust", "{answer}");
    assert!(
        matches!(row.get("kind"), Some(RdfTerm::Literal { value, .. }) if value == "function"),
        "{answer}"
    );
    assert!(
        matches!(row.get("revision"), Some(RdfTerm::Literal { .. })),
        "captured revision: {answer}"
    );
    let request = crate::workspace_client::symbol_source_request(
        identity,
        &rift_protocol::identity::SymbolNamespace::Local,
        "lib.rs",
    )?;
    let lookup = harness::proxied_result(client, "symbols", &request)
        .await?
        .structured_content
        .ok_or("candidate result")?;
    let candidate = &lookup["symbols"][0];
    assert_eq!(candidate["symbol"], request["symbol"], "{lookup}");
    assert_eq!(candidate["name"], "beacon", "{lookup}");
    let [declaration] = candidate["sources"]
        .as_array()
        .ok_or("source declarations")?
        .as_slice()
    else {
        return Err(format!("one original seed binding: {lookup}").into());
    };
    let uri = rift_protocol::identity::SourceAddress::parse(
        declaration["source"]
            .as_str()
            .ok_or("original source URI")?,
    )?;
    assert_eq!(
        uri.target(),
        &rift_protocol::identity::SourceTarget::Path("lib.rs".into())
    );
    let range = uri.range().ok_or("captured byte range")?;
    for (field, actual) in [("start", range.start), ("end", range.end)] {
        let Some(RdfTerm::Literal { value, .. }) = row.get(field) else {
            return Err("captured byte range".into());
        };
        assert_eq!(actual, value.parse::<u64>()?, "{lookup}");
    }
    let Some(RdfTerm::Literal {
        value: expected, ..
    }) = row.get("source")
    else {
        return Err("captured source bytes".into());
    };
    let resource = client
        .read_resource(ReadResourceRequestParams::new(uri.to_string()))
        .await?;
    let [rmcp::model::ResourceContents::TextResourceContents { text, .. }] =
        resource.contents.as_slice()
    else {
        return Err(format!("text bytes at {uri}").into());
    };
    assert_eq!(text, expected, "{uri}");
    Ok(())
}

/// CLI reads keep repository-served records separate before and after shutdown.
///
/// Every stop stage, including the log drain, must finish successfully.
#[tokio::test]
async fn a_repository_served_workspace_answers_its_own_records() -> TestResult {
    let main = laid_out_workspace(
        &[
            ("lib.rs", LIBRARY),
            (
                "Cargo.toml",
                "[package]\nname = \"fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n",
            ),
        ],
        &harness::assigned_port_key()?,
    )?;
    fixture_git(main.path(), &["init", "-q"])?;
    fixture_git(main.path(), &["add", "lib.rs", "Cargo.toml", "rift.toml"])?;
    fixture_git(
        main.path(),
        &["-c", "commit.gpgsign=false", "commit", "-qm", "add sources"],
    )?;
    let linked_parent = tempfile::tempdir()?;
    let linked = linked_parent.path().join("linked");
    fixture_git(
        main.path(),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().ok_or("the fixture path is UTF-8")?,
            "HEAD",
        ],
    )?;
    let roots = [
        std::fs::canonicalize(main.path())?,
        std::fs::canonicalize(&linked)?,
    ];
    let failure_window = FailureWindow::begin_over(&[roots[0].as_path(), roots[1].as_path()]);
    let state_directory = rift_mcp::repository::serving_state_directory(main.path());
    let (mut child, stderr) = repository_foreground(&roots[0], &state_directory).await?;

    let mut clients = Vec::new();
    for root in &roots {
        let client = proxy_client(root).await?;
        harness::in_worktree(root, async {
            await_workspace_ready(&client).await?;
            repository_beacon(&client).await
        })
        .await?;
        clients.push(client);
    }
    for (index, root) in roots.iter().enumerate() {
        let own = roots[index].display().to_string();
        let other = roots[1 - index].display().to_string();
        let records = recorded(root, &[]).await?;
        assert!(
            records.iter().any(|record| record.contains(&own)),
            "{own} answers a record naming it: {records:?}"
        );
        assert!(
            !records.iter().any(|record| is_record_of(record, &other)),
            "{own} answers no record of {other}: {records:?}"
        );
    }
    for client in clients {
        client.cancel().await?;
    }
    stop_repository_foreground(&roots[0], &mut child).await?;

    let stop_lines = stderr.text().await?;
    let stages = stop_lines
        .lines()
        .filter(|line| line.contains("stop stage ended"))
        .collect::<Vec<_>>();
    assert!(
        stages.iter().any(|line| line.contains("stage=log drain")),
        "the repository stop runs a log drain stage: {stages:#?}"
    );
    // Export carries diagnostics only; a configured collector can fail or time out.
    for stage in &stages {
        if !stage.contains("stage=otlp export") {
            assert!(
                stage.contains("outcome=ok"),
                "every local stop stage ends ok: {stages:#?}"
            );
        }
    }
    for (index, root) in roots.iter().enumerate() {
        let output = run_rift(root, &["server", "logs"]).await?;
        require_success(&output, "rift server logs after the stop")?;
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            printed.contains(&root.display().to_string()),
            "the stopped workspace's store answers its records: {printed}"
        );
        let other = roots[1 - index].display().to_string();
        assert!(
            !printed.lines().any(|record| is_record_of(record, &other)),
            "the stopped workspace's store holds no record of the other: {printed}"
        );
    }
    failure_window.passed();
    Ok(())
}

/// Whether `record` is a record of the workspace at `root`: it names that workspace as its
/// own `workspace` or `root`. A record of one worktree may name another as the peer it was
/// seeded from without being that worktree's record.
fn is_record_of(record: &str, root: &str) -> bool {
    [format!("workspace={root} "), format!("root={root} ")]
        .iter()
        .any(|field| record.contains(field.as_str()))
}

/// A stopped workspace's persisted records remain readable with invalid configuration and a held election.
#[tokio::test]
async fn stopped_logs_ignore_invalid_configuration_and_a_held_election() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _stop = StopOnDrop::new(root);
    let failure_window = FailureWindow::begin(root);
    require_success(&run_rift(root, &["server", "start"]).await?, "server start")?;
    require_success(&run_rift(root, &["server", "stop"]).await?, "server stop")?;
    let before = run_rift(root, &["server", "logs"]).await?;
    require_success(&before, "stopped logs")?;
    assert!(
        !before.stdout.is_empty(),
        "the stopped server left persisted diagnostics"
    );
    let json = run_rift(root, &["server", "logs", "--json"]).await?;
    require_success(&json, "stopped logs as JSON Lines")?;
    let documents = String::from_utf8(json.stdout)?;
    let records: Vec<serde_json::Value> = documents
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert!(
        !records.is_empty(),
        "one JSON object per record: {documents}"
    );
    let reference = rift::reference::reference()?;
    let schema = reference
        .commands
        .iter()
        .find(|command| {
            command
                .path
                .iter()
                .map(String::as_str)
                .eq(["server", "logs"])
        })
        .and_then(|command| command.outcome_schema.as_ref())
        .ok_or("rift server logs must have a record schema")?;
    let validator = jsonschema::validator_for(&serde_json::to_value(schema)?)?;
    for record in &records {
        validator
            .validate(record)
            .map_err(|error| format!("server logs record breaks its schema: {error}"))?;
        for member in [
            "recorded_at",
            "level",
            "target",
            "component",
            "operation",
            "message",
        ] {
            assert!(record[member].is_string(), "{member} in {record}");
        }
        assert!(record["fields"].is_object(), "{record}");
    }
    std::fs::write(root.join("rift.toml"), "[invalid configuration")?;
    let guard = rift_mcp::claim(root)?;
    let after = run_rift(root, &["server", "logs"]).await?;
    require_success(
        &after,
        "logs with invalid configuration and a held election",
    )?;
    assert_eq!(
        after.stdout, before.stdout,
        "logs read storage independently of server state"
    );
    drop(guard);
    failure_window.passed();
    Ok(())
}
