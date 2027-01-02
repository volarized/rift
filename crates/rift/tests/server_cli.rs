//! Real-binary contract of `rift server start|stop|restart|status`.
//!
//! Every test drives the compiled `rift` binary against a throwaway
//! workspace fixture, whose server binds a port of its own rather than the
//! first free port of the default range concurrent suites share. The
//! `election` nextest group admits one of these tests at a time.
//! Each fixture's `rift.toml` accepts a 60-second idle timeout as an
//! orphan-safety net, and a drop guard stops any server a failed test leaves
//! behind.

use crate::harness;
use crate::serving_port::assigned_port;
use crate::test_case;
use crate::workspace_client::query;

mod engine_tree;

use std::error::Error;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rift_mcp::{START_POLL_ATTEMPT_COUNT, START_WAIT_MAX, ServerPresence, probe, stderr_file_path};
use rift_protocol::lock::{
    ProductIdentity, SERVER_LOCK_FILE_NAME, SERVER_PORT_MAX, SERVER_PORT_MIN, SERVER_TOKEN_LENGTH,
    ServerLock,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The executable supplied by the test runner, remapped when using an archive.
fn rift_binary() -> TestResult<PathBuf> {
    std::env::var_os("CARGO_BIN_EXE_rift")
        .map(PathBuf::from)
        .ok_or_else(|| "test runner must provide CARGO_BIN_EXE_rift".into())
}

/// A command running [`rift_binary`] that carries the test's
/// [`test_case::TEST_CASE_NAME_ATTRIBUTE`], under the [`harness::test_home`].
fn rift_command() -> TestResult<Command> {
    let mut command = Command::new(rift_binary()?);
    harness::with_test_home(test_case::with_test_case_name(&mut command));
    Ok(command)
}

/// What a foreground server's failure window registers it as.
const FOREGROUND_LABEL: &str = "rift server start --foreground";

/// The exit status of `child` once it exited, recorded in the test's failure window.
fn exited(child: &mut Child) -> Option<std::process::ExitStatus> {
    let status = child.try_wait().ok().flatten()?;
    harness::record_exit(child.id(), status);
    Some(status)
}

/// The text of `server.json` in `root`, or why it could not be read, for a failure that
/// finds the document still there.
fn document_text(root: &Path) -> String {
    fs::read_to_string(document_path(root)).unwrap_or_else(|error| format!("not read: {error}"))
}

/// Pause between polls of any awaited condition.
const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Poll attempts while waiting on a server to disappear, a child to exit,
/// or a port to refuse again: 10 seconds.
const GONE_POLL_ATTEMPT_COUNT: u32 = 100;
/// Bound on one probing TCP connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// Concurrent `rift server start` invocations in the election race.
const CONCURRENT_START_COUNT: usize = 4;
/// Source files in the workspace used by preparation and rewrite stop tests.
const LARGE_FIXTURE_FILES: usize = 3_000;
/// Documented declarations per file in the large workspace fixture.
const LARGE_FIXTURE_DECLARATIONS: usize = 12;
/// The startup stages recorded when a foreground server misses its start window.
const STARTUP_TRACE_FILTER: &str =
    "rift=info,rift_mcp=info,rift_server=info,rift_index=info,rift_mcp::validation=debug";
/// Test child variables that retain the server lifecycle lines this suite reads.
const SERVER_LOG_VARIABLES: [(&str, &str); 2] =
    [("RUST_LOG", STARTUP_TRACE_FILTER), ("NO_COLOR", "1")];
/// Bytes of a foreground server's standard error the test retains while it starts.
///
/// The reader drains every byte past this bound, so a server cannot wait on a full pipe while
/// its first index build runs. The retained output records the stage reached at a refusal.
const STARTUP_STDERR_BYTES_MAX: usize = 4 << 20;
/// How long the process may still run after `server.json` goes.
///
/// The serving process retires its own document, by dropping the election guard
/// immediately before it leaves, so a poll can land between the two. The stop bounds
/// that window; it does not remove it.
const DOCUMENT_GONE_GRACE: Duration = Duration::from_secs(2);
/// One foreground server stop, including observed process exit.
const DATABASE_REOPEN_STOP_BOUND: Duration = Duration::from_secs(5);
/// How long the server serves before the stop that tests the stop's own budget.
///
/// It outlasts `SERVER_STOP_DEADLINE`, the server-side stop's span, so a deadline
/// derived where the server began listening would already be spent when the stop lands.
const IDLE_SPAN_PAST_STOP_DEADLINE: Duration = Duration::from_secs(9);
/// How long a signalled foreground server has to leave: the five-second stop bound, which
/// the server's own four-second `SERVER_STOP_DEADLINE` sits inside.
#[cfg(unix)]
const STOP_EXIT_BOUND: Duration = Duration::from_secs(5);

fn stale_identity() -> ProductIdentity {
    ProductIdentity {
        version: "0.0.1".to_owned(),
    }
}

/// The `[dependencies]` table of every fixture but [`probing_workspace`].
///
/// Rift runs the standard library version probes by default, and a server start spawns
/// `rustup` and `rustc` for them. They answer from the machine's own toolchain, so a
/// fixture that reads none of their answers pins its package context.
const PROBES_DISABLED: &str = "[dependencies]\nresolution = \"static\"\n";

/// A workspace fixture: one Rust source and a `rift.toml` that turns the version probes
/// off, whose `[server]` idle timeout reaps any orphaned server within a minute, and whose
/// server binds an [`assigned_port`].
fn workspace() -> TestResult<tempfile::TempDir> {
    workspace_with_server_keys(&format!("port = {}\n", assigned_port()?))
}

/// The same fixture under the shipped `[dependencies]` table, whose version probes a
/// case gives its own programs to run.
#[cfg(unix)]
fn probing_workspace() -> TestResult<tempfile::TempDir> {
    workspace_with_tables("", &format!("port = {}\n", assigned_port()?))
}

/// The same fixture on the default serving range: a second server elected in the
/// workspace binds whether or not the first server's port is free yet.
fn workspace_on_the_default_range() -> TestResult<tempfile::TempDir> {
    workspace_with_server_keys("")
}

/// The fixture with `keys` added to its `[server]` table.
fn workspace_with_server_keys(keys: &str) -> TestResult<tempfile::TempDir> {
    workspace_with_tables(PROBES_DISABLED, keys)
}

/// The fixture with `tables` ahead of its `[server]` table and `keys` in that table.
fn workspace_with_tables(tables: &str, keys: &str) -> TestResult<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n")?;
    fs::write(
        directory.path().join("rift.toml"),
        format!("{tables}[server]\ntimeouts.idle = \"60s\"\n{keys}"),
    )?;
    Ok(directory)
}

/// Holds one port the server may select, so foreground serving exits at bind.
fn held_port_in_range() -> TestResult<TcpListener> {
    for port in SERVER_PORT_MIN..=SERVER_PORT_MAX {
        if let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            return Ok(listener);
        }
    }
    Err("no free port in the serving range".into())
}

/// Fills the fixture with [`LARGE_FIXTURE_FILES`] Rust files under `src`, each declaring
/// [`LARGE_FIXTURE_DECLARATIONS`] documented functions.
fn write_large_fixture(root: &Path) -> TestResult {
    write_large_fixture_with_value(root, 0)
}

/// Writes a changed function value when the fixture is rewritten.
fn write_large_fixture_with_value(root: &Path, value: u64) -> TestResult {
    use std::fmt::Write as _;

    let source = root.join("src");
    fs::create_dir_all(&source)?;
    for file in 0..LARGE_FIXTURE_FILES {
        let mut contents = String::new();
        for declaration in 0..LARGE_FIXTURE_DECLARATIONS {
            writeln!(
                contents,
                "/// Beacon {declaration} in file {file}.\npub fn beacon_{file}_{declaration}(value: \
                 u64) -> u64 {{\n    value + {declaration} + {value}\n}}\n"
            )?;
        }
        fs::write(source.join(format!("file_{file}.rs")), contents)?;
    }
    Ok(())
}

/// Stops the fixture's server when a test unwinds, best effort.
struct StopOnDrop {
    root: PathBuf,
}

impl StopOnDrop {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
        }
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let Ok(mut command) = rift_command() else {
            return;
        };
        let _ = command
            .args(["server", "stop"])
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// A foreground server's standard error, drained while the server starts.
struct StderrWatch {
    bytes: Arc<Mutex<Vec<u8>>>,
    marks: Arc<Mutex<StderrMarks>>,
    reader: std::thread::JoinHandle<()>,
}

/// The message the server's stop opens with, the instant its stage deadline starts.
const STOPPING_MESSAGE: &[u8] = b"MCP server stopping";

/// When the reader saw the server reach points of its stop, on the test's monotonic clock.
#[derive(Clone, Copy, Debug, Default)]
struct StderrMarks {
    /// The first read that carried [`STOPPING_MESSAGE`].
    stopping: Option<std::time::Instant>,
    /// The last read that carried bytes.
    last_write: Option<std::time::Instant>,
    /// The read that found the stream closed: the server and every process holding its
    /// stderr had exited.
    closed: Option<std::time::Instant>,
}

impl StderrWatch {
    /// Drains the piped stderr of `child` on another thread so the foreground server can
    /// keep writing startup records. The retained prefix stays bounded for the failure
    /// message. The child is registered in the test's failure window under `label`, and
    /// every byte read lands in its stderr copy there.
    fn spawn(child: &mut Child, label: &str) -> TestResult<Self> {
        let mut stream: ChildStderr = child.stderr.take().ok_or("the child's stderr is piped")?;
        harness::register_process(child.id(), label);
        let mut copy = harness::stderr_copy(child.id());
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&bytes);
        let marks = Arc::new(Mutex::new(StderrMarks::default()));
        let marked = Arc::clone(&marks);
        let reader = std::thread::spawn(move || {
            let mut buffer = [0_u8; 8 << 10];
            // The bytes before this read that the stopping message could start in.
            let mut carried: Vec<u8> = Vec::new();
            loop {
                let count = match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => count,
                };
                let now = std::time::Instant::now();
                if let Some(copy) = &mut copy {
                    copy.write(&buffer[..count]);
                }
                carried.extend_from_slice(&buffer[..count]);
                {
                    let mut marks = marked
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    marks.last_write = Some(now);
                    if marks.stopping.is_none()
                        && carried
                            .windows(STOPPING_MESSAGE.len())
                            .any(|window| window == STOPPING_MESSAGE)
                    {
                        marks.stopping = Some(now);
                    }
                }
                let keep = carried.len().min(STOPPING_MESSAGE.len());
                carried.drain(..carried.len() - keep);
                let mut retained = captured
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let room = STARTUP_STDERR_BYTES_MAX.saturating_sub(retained.len());
                retained.extend_from_slice(&buffer[..count.min(room)]);
            }
            marked
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .closed = Some(std::time::Instant::now());
        });
        Ok(Self {
            bytes,
            marks,
            reader,
        })
    }

    /// When the reader saw the server reach each point of its stop so far.
    fn marks(&self) -> StderrMarks {
        *self
            .marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Standard error retained so far, for a start refusal before the child ends.
    fn snapshot(&self) -> String {
        let retained = self
            .bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        String::from_utf8_lossy(&retained).into_owned()
    }

    /// The last bytes of standard error retained once the child's stream closed, for a
    /// failure after the child ended, bounded by [`harness::bounded_tail`].
    ///
    /// The wait for the reader is bounded, so a stream another process still holds open
    /// delays the failure message and never the test's own deadline.
    fn after_exit(&self) -> String {
        let _ = wait_for(GONE_POLL_ATTEMPT_COUNT, "the stderr reader to end", || {
            self.reader.is_finished().then_some(())
        });
        harness::bounded_tail(&self.snapshot())
    }

    /// Waits for the reader once the foreground child ended.
    fn finished(self) -> TestResult<String> {
        let Self { bytes, reader, .. } = self;
        reader
            .join()
            .map_err(|_panic| "the foreground server stderr reader panicked")?;
        let mut retained = bytes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes = std::mem::take(&mut *retained);
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// Reads a foreground child's validated document after it publishes.
///
/// A foreground child claims the election before it binds and publishes. This read leaves that
/// claim alone while the test waits; the document is written only after the transport binds.
fn published_foreground_document(root: &Path, child_pid: u32) -> Option<ServerLock> {
    let bytes = fs::read(document_path(root)).ok()?;
    let lock: ServerLock = serde_json::from_slice(&bytes).ok()?;
    lock.validate().ok()?;
    (lock.pid == child_pid).then_some(lock)
}

/// Waits for the foreground server's document and records what its child reached on failure.
fn wait_for_foreground_server(
    root: &Path,
    child: &mut Child,
    stderr: &StderrWatch,
) -> TestResult<ServerLock> {
    match wait_for(START_POLL_ATTEMPT_COUNT, "the foreground server", || {
        published_foreground_document(root, child.id())
    }) {
        Ok(serving) => Ok(serving),
        Err(error) => {
            let status = exited(child);
            Err(format!(
                "{error}; foreground server status: {status:?}; stderr: {}",
                harness::bounded_tail(&stderr.snapshot())
            )
            .into())
        }
    }
}

/// Runs the real binary with `arguments` inside the fixture workspace, under
/// [`SERVER_LOG_VARIABLES`]; a started server inherits them too.
fn rift(root: &Path, arguments: &[&str]) -> TestResult<Output> {
    rift_with_variables(root, arguments, &[])
}

/// Runs the CLI with [`SERVER_LOG_VARIABLES`], then `variables`, added to the inherited
/// environment; a started server inherits them too.
fn rift_with_variables(
    root: &Path,
    arguments: &[&str],
    variables: &[(&str, &str)],
) -> TestResult<Output> {
    Ok(rift_command()?
        .args(arguments)
        .envs(SERVER_LOG_VARIABLES)
        .envs(variables.iter().copied())
        .current_dir(root)
        .stdin(Stdio::null())
        .output()?)
}

/// Parenthesis nesting past the default `[providers.syntax] max_depth` of 512.
const DEEP_NESTING: usize = 600;

/// One Rust file whose expression nests past the default syntax depth bound.
fn deep_source() -> String {
    format!(
        "pub fn deep() -> i32 {{ {open}1{close} }}\n",
        open = "(".repeat(DEEP_NESTING),
        close = ")".repeat(DEEP_NESTING),
    )
}

/// Starts the workspace's server with `variables`, then polls `search` for
/// `query` until the answer holds `expected`.
fn started_answer_holding(
    root: &Path,
    variables: &[(&str, &str)],
    query: &str,
    expected: &str,
) -> TestResult<String> {
    let started = rift_with_variables(root, &["server", "start"], variables)?;
    require_success(&started, "start with variables")?;
    let serving = serving_document(root).ok_or("probe must report the started server")?;
    wait_for(START_POLL_ATTEMPT_COUNT, expected, || {
        search_request(serving.port, &serving.token, query)
            .ok()
            .filter(|answer| answer.contains(expected))
    })
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn require_success(output: &Output, what: &str) -> TestResult {
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{what} must succeed: status {:?}, stdout {:?}, stderr {:?}",
        output.status,
        stdout_of(output),
        String::from_utf8_lossy(&output.stderr),
    )
    .into())
}

/// The `(port, pid)` a listening line names.
fn listening_facts(stdout: &str) -> TestResult<(u16, u32)> {
    let address = stdout
        .split_once("127.0.0.1:")
        .ok_or_else(|| format!("no listening address in {stdout:?}"))?
        .1;
    let port = address
        .split_once(' ')
        .ok_or_else(|| format!("no port terminator in {stdout:?}"))?
        .0
        .parse::<u16>()?;
    let pid = stdout
        .split_once("(pid ")
        .ok_or_else(|| format!("no pid in {stdout:?}"))?
        .1
        .split_once(')')
        .ok_or_else(|| format!("no pid terminator in {stdout:?}"))?
        .0
        .parse::<u32>()?;
    Ok((port, pid))
}

fn document_path(root: &Path) -> PathBuf {
    root.join(".rift").join(SERVER_LOCK_FILE_NAME)
}

fn wait_for_initial_trigram_index(connection: &rusqlite::Connection) -> TestResult {
    wait_for(
        START_POLL_ATTEMPT_COUNT,
        "the initial file rows to reach the trigram index",
        || {
            let (file_rows, pending) = connection
                .query_row(
                    "SELECT (SELECT count(*) FROM lexical_documents \
                     WHERE file_content IS NOT NULL), \
                     (SELECT count(*) FROM lexical_trigram_pending)",
                    [],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
                .ok()?;
            (file_rows > 0 && pending == 0).then_some(())
        },
    )?;
    Ok(())
}

/// Polls `condition` every [`POLL_INTERVAL`] up to `attempts` times, and for no
/// longer than those attempts span at that interval.
///
/// A condition that probes the workspace is not instant: a probe of a port
/// nothing accepts on spends its whole connect timeout, which on Windows is
/// every refused port, so counting alone would stretch the wait several times
/// over.
fn wait_for<T>(
    attempts: u32,
    what: &str,
    mut condition: impl FnMut() -> Option<T>,
) -> TestResult<T> {
    let deadline = std::time::Instant::now() + POLL_INTERVAL.saturating_mul(attempts);
    for _ in 0..attempts {
        if let Some(value) = condition() {
            return Ok(value);
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Err(format!("timed out waiting for {what}").into())
}

/// The server's own stop line, as its stderr rendered it: the record lies outside every
/// span, so its `key=value` fields, string values without quotes, print before the
/// message.
fn stop_line_of(stderr: &str) -> TestResult<&str> {
    stderr
        .lines()
        .find(|line| line.ends_with("MCP server stopped"))
        .ok_or_else(|| format!("serving must end before the process leaves: {stderr:?}").into())
}

pub(crate) fn serving_document(root: &Path) -> Option<ServerLock> {
    match probe(root) {
        ServerPresence::Serving(lock) => Some(*lock),
        ServerPresence::Starting | ServerPresence::Stale(_) | ServerPresence::Absent => None,
    }
}

/// Calls the `search` tool over the served MCP path and reads the whole answer.
///
/// The server serves MCP statelessly with JSON responses, so one authorized
/// `POST` carries the whole call and the reply arrives on the same connection,
/// which `Connection: close` ends. A query matching every unit of the large
/// fixture keeps the request in flight while the stop lands.
fn search_request(port: u16, token: &str, query: &str) -> TestResult<String> {
    search_request_with_timeout(port, token, query, None)
}

fn search_request_with_timeout(
    port: u16,
    token: &str,
    query: &str,
    timeout: Option<Duration>,
) -> TestResult<String> {
    let request = lexical_query(query)?;
    tool_request_with_timeout(
        port,
        token,
        "search",
        &serde_json::to_value(query::tool_params(&request)?)?,
        timeout,
    )
}

fn lexical_query(query: &str) -> TestResult<rift_protocol::query::QueryParams> {
    let selected = serde_json::from_value(serde_json::json!({"query": query}))?;
    query::projected_retrieval(
        &selected,
        "?matched_by ?target",
        "?hit :matched_by/:value ?matched_by; :hit/:target ?target .",
    )
}

fn tool_request_with_timeout(
    port: u16,
    token: &str,
    name: &str,
    arguments: &serde_json::Value,
    timeout: Option<Duration>,
) -> TestResult<String> {
    let body = serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments},
    }))?;
    let head = format!(
        "POST /api/mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {length}\r\nConnection: close\r\n\r\n",
        length = body.len()
    );
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
    if let Some(timeout) = timeout {
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
    }
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

fn symbol_request(port: u16, token: &str, name: &str, path: &str) -> TestResult<String> {
    mcp_request(
        port,
        token,
        "tools/call",
        &serde_json::json!({"name": "search", "arguments": query::tool_params(&query::declaration(name, path))?}),
    )
}

/// One authorized JSON-RPC `method` over the served MCP path, as the raw HTTP answer.
fn mcp_request(
    port: u16,
    token: &str,
    method: &str,
    params: &serde_json::Value,
) -> TestResult<String> {
    let body = serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": params,
    }))?;
    let head = format!(
        "POST /api/mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {length}\r\nConnection: close\r\n\r\n",
        length = body.len()
    );
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

/// The JSON body of one raw HTTP answer.
fn answer_body(answer: &str) -> TestResult<serde_json::Value> {
    let body = answer
        .split_once("\r\n\r\n")
        .ok_or("the MCP response must contain an HTTP body")?
        .1;
    Ok(serde_json::from_str(body)?)
}

fn lexical_content_hit(
    answer: &str,
    path: &str,
) -> TestResult<(serde_json::Value, serde_json::Value)> {
    let body = answer
        .split_once("\r\n\r\n")
        .ok_or("the MCP response must contain an HTTP body")?
        .1;
    let response: serde_json::Value = serde_json::from_str(body)?;
    let answer = &response["result"]["structuredContent"];
    let rows = query::rows(answer)?;
    let row = rows
        .iter()
        .find(|row| {
            query::literal(row, "path").is_ok_and(|value| value == path)
                && query::literal(row, "matched_by").is_ok_and(|value| value == "content")
        })
        .cloned()
        .ok_or_else(|| format!("search must return {path} through lexical content: {answer}"))?;
    Ok((row, answer.clone()))
}

fn wait_for_lexical_content_hit(
    port: u16,
    token: &str,
    query: &str,
    path: &str,
) -> TestResult<(serde_json::Value, serde_json::Value)> {
    let deadline =
        std::time::Instant::now() + POLL_INTERVAL.saturating_mul(START_POLL_ATTEMPT_COUNT);
    let arguments = serde_json::to_value(query::tool_params(&lexical_query(query)?)?)?;
    let mut last_response = String::from("no response received");
    for _ in 0..START_POLL_ATTEMPT_COUNT {
        match tool_request_with_timeout(port, token, "search", &arguments, Some(CONNECT_TIMEOUT)) {
            Ok(answer) => match lexical_content_hit(&answer, path) {
                Ok(hit) => return Ok(hit),
                Err(error) => last_response = error.to_string(),
            },
            Err(error) => last_response = error.to_string(),
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    Err(format!("timed out waiting for the lexical content hit: {last_response}").into())
}

/// Starts a foreground server under [`SERVER_LOG_VARIABLES`] and returns once it
/// published its document, with the watch on its standard error that every stop of it
/// passes to [`stop_foreground_server`].
fn start_foreground_server(root: &Path) -> TestResult<(Child, ServerLock, StderrWatch)> {
    start_foreground_server_with(root, &[])
}

/// [`start_foreground_server`] with `variables` laid over [`SERVER_LOG_VARIABLES`].
fn start_foreground_server_with(
    root: &Path,
    variables: &[(&str, &str)],
) -> TestResult<(Child, ServerLock, StderrWatch)> {
    let mut child = rift_command()?
        .args(["server", "start", "--foreground"])
        .envs(SERVER_LOG_VARIABLES)
        .envs(variables.iter().copied())
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = StderrWatch::spawn(&mut child, FOREGROUND_LABEL)?;
    match wait_for_foreground_server(root, &mut child, &stderr) {
        Ok(serving) => Ok((child, serving, stderr)),
        Err(error) => {
            let _ = child.kill();
            if let Ok(status) = child.wait() {
                harness::record_exit(child.id(), status);
            }
            Err(error)
        }
    }
}

/// Stops the foreground server and requires a clean exit inside the stop bound.
///
/// A failure after the stop request carries the server's exit status and the last bytes
/// the server wrote to its standard error, which `stderr` watches: the rendered error
/// behind a failed status and the record of each stop stage, including the stages after
/// the log store closed, which reach stderr alone.
fn stop_foreground_server(root: &Path, child: &mut Child, stderr: &StderrWatch) -> TestResult {
    let started = std::time::Instant::now();
    let deadline = started + DATABASE_REOPEN_STOP_BOUND;
    let mut stop = rift_command()?
        .args(["server", "stop"])
        .envs(SERVER_LOG_VARIABLES)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut exits = StopExits::default();
    loop {
        let stop_status = stop.try_wait()?;
        let server_status = exited(child);
        exits.observe(stop_status.is_some(), server_status.is_some());
        if let (Some(stop_status), Some(server_status)) = (stop_status, server_status) {
            let stop_output = stop.wait_with_output()?;
            require_success(&stop_output, "stop the foreground server")?;
            let elapsed = exits.render(started, &stderr.marks());
            assert!(
                stop_status.success(),
                "stop command must exit cleanly: {stop_status:?}; {elapsed}"
            );
            assert!(
                server_status.success(),
                "foreground server must exit cleanly: {server_status:?} (the server's own exit \
                 status); {elapsed}; stderr: {}",
                stderr.after_exit()
            );
            assert!(
                started.elapsed() <= DATABASE_REOPEN_STOP_BOUND,
                "stop and observed process exit must fit {DATABASE_REOPEN_STOP_BOUND:?}; \
                 {elapsed}"
            );
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            let still_running = match (stop_status.is_some(), server_status) {
                (false, None) => "the stop command and the server",
                (false, Some(_)) => "the stop command",
                (true, None) => "the server",
                (true, Some(_)) => "neither",
            };
            let _ = stop.kill();
            let _ = stop.wait();
            // A status the server reported before the kill is its own; one after it is
            // the kill's, which Windows reports as exit status 1.
            let server_status = if let Some(status) = server_status {
                format!("{status:?} (the server's own exit status)")
            } else {
                let _ = child.kill();
                let status = child.wait()?;
                harness::record_exit(child.id(), status);
                format!("{status:?} (the harness killed the server)")
            };
            return Err(format!(
                "stop and process exit exceeded {DATABASE_REOPEN_STOP_BOUND:?}; still running \
                 at the bound: {still_running}; server status: {server_status}; {}; stderr: {}",
                exits.render(started, &stderr.marks()),
                stderr.after_exit()
            )
            .into());
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// When the stop helper first observed each process exited, on the test's monotonic clock.
#[derive(Debug, Default)]
struct StopExits {
    stop: Option<std::time::Instant>,
    server: Option<std::time::Instant>,
}

impl StopExits {
    /// Records the first poll that found the stop command or the server exited.
    fn observe(&mut self, stop_exited: bool, server_exited: bool) {
        let now = std::time::Instant::now();
        if stop_exited {
            self.stop.get_or_insert(now);
        }
        if server_exited {
            self.server.get_or_insert(now);
        }
    }

    /// The milliseconds from the stop request at `started` to each point of the stop:
    /// `elapsed since the stop request: MCP server stopping 412 ms, last stderr write
    /// 4420 ms, stderr closed 4431 ms, server exit observed 4501 ms, stop command exit
    /// observed 4602 ms`; a point not reached reads `not reached`.
    fn render(&self, started: std::time::Instant, marks: &StderrMarks) -> String {
        let since = |instant: Option<std::time::Instant>| {
            instant.map_or_else(
                || "not reached".to_owned(),
                |instant| {
                    format!(
                        "{} ms",
                        instant.saturating_duration_since(started).as_millis()
                    )
                },
            )
        };
        format!(
            "elapsed since the stop request: MCP server stopping {}, last stderr write {}, \
             stderr closed {}, server exit observed {}, stop command exit observed {}",
            since(marks.stopping),
            since(marks.last_write),
            since(marks.closed),
            since(self.server),
            since(self.stop),
        )
    }
}

/// Whether one `rift server stop` printed the line that reports success.
fn reports_stopped(output: &Output) -> bool {
    stdout_of(output).contains("rift server stopped")
}

/// Waits until a fresh connect to `port` is refused again.
fn wait_until_port_refuses(port: u16) -> TestResult {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the released port to refuse",
        || {
            TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
                .is_err()
                .then_some(())
        },
    )
}

/// A proxy nothing listens on, which the loopback requests must never take.
const DEAD_PROXY: &str = "http://127.0.0.1:9";

#[test]
fn a_proxy_variable_leaves_the_loopback_requests_direct() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let proxies = [
        ("HTTP_PROXY", DEAD_PROXY),
        ("HTTPS_PROXY", DEAD_PROXY),
        ("ALL_PROXY", DEAD_PROXY),
        ("http_proxy", DEAD_PROXY),
    ];
    let started = rift_with_variables(root, &["server", "start"], &proxies)?;
    require_success(&started, "start under a proxy variable")?;
    let (port, _) = listening_facts(&stdout_of(&started))?;
    let stopped = rift_with_variables(root, &["server", "stop"], &proxies)?;
    require_success(&stopped, "stop under a proxy variable")?;
    assert!(
        stdout_of(&stopped).contains("rift server stopped"),
        "the stop request reached the server: {:?}",
        stdout_of(&stopped)
    );
    wait_until_port_refuses(port)?;
    failure_window.passed();
    Ok(())
}

/// Without `RUST_LOG`, a command's terminal shows its own lines plus warnings and errors: the
/// `info` record of the server it spawns stays off it. The detached server, whose stderr is its
/// log, keeps its `info` startup line.
#[test]
fn a_detached_start_keeps_info_records_off_its_terminal_and_in_the_server_log() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let started = rift_command()?
        .args(["server", "start"])
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .current_dir(root)
        .stdin(Stdio::null())
        .output()?;
    require_success(&started, "start without RUST_LOG")?;
    assert!(
        stdout_of(&started).contains("rift server listening on 127.0.0.1:"),
        "{:?}",
        stdout_of(&started)
    );
    let terminal = String::from_utf8_lossy(&started.stderr);
    assert!(
        !terminal.contains("detached server spawned") && !terminal.contains(" INFO "),
        "the command's terminal carries no info record: {terminal:?}"
    );
    let server_log = fs::read_to_string(stderr_file_path(root)?)?;
    assert!(
        server_log.contains("MCP server ready"),
        "the detached server's stderr keeps its info startup line: {server_log:?}"
    );

    let stopped = rift(root, &["server", "stop"])?;
    require_success(&stopped, "stop")?;
    failure_window.passed();
    Ok(())
}

#[test]
fn start_serves_stop_shuts_down_and_both_repeat_idempotently() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let started = rift_with_variables(root, &["server", "start"], &SERVER_LOG_VARIABLES)?;
    require_success(&started, "first start")?;
    let stdout = stdout_of(&started);
    assert!(
        stdout.contains("rift server listening on 127.0.0.1:"),
        "{stdout:?}"
    );
    let (port, pid) = listening_facts(&stdout)?;

    let document: ServerLock = serde_json::from_slice(&fs::read(document_path(root))?)?;
    document
        .validate()
        .map_err(|violation| format!("{violation:?}"))?;
    assert_eq!((document.port, document.pid), (port, pid));
    let serving = serving_document(root).ok_or("probe must report the started server")?;
    assert_eq!(serving, document);

    let repeated = rift(root, &["server", "start"])?;
    require_success(&repeated, "repeated start")?;
    let repeated_stdout = stdout_of(&repeated);
    assert!(
        repeated_stdout.contains("rift server already listening on 127.0.0.1:"),
        "{repeated_stdout:?}"
    );
    assert_eq!(listening_facts(&repeated_stdout)?, (port, pid));

    // The detached server's stderr lands in the workspace file the start
    // truncated for it, where its own startup lines are the first content.
    let stderr = fs::read_to_string(stderr_file_path(root)?)?;
    assert!(
        stderr.contains("MCP server ready"),
        "the detached server's stderr file carries its startup line: {stderr:?}"
    );

    let stopped = rift(root, &["server", "stop"])?;
    require_success(&stopped, "stop")?;
    assert!(
        stdout_of(&stopped).contains("rift server stopped"),
        "{:?}",
        stdout_of(&stopped)
    );
    assert!(
        !document_path(root).exists(),
        "a graceful stop retires server.json; server.json: {}",
        document_text(root)
    );
    assert!(
        serving_document(root).is_none(),
        "probe must not report a stopped server"
    );
    wait_until_port_refuses(port)?;

    let stopped_again = rift(root, &["server", "stop"])?;
    require_success(&stopped_again, "repeated stop")?;
    assert!(
        stdout_of(&stopped_again).contains(&not_running_line(root)),
        "{:?}",
        stdout_of(&stopped_again)
    );
    failure_window.passed();
    Ok(())
}

/// Longest a `rift server stop` waits for a server to leave, as the CLI bounds it.
const STOP_WAIT_MAX: Duration = Duration::from_secs(10);

/// The `[server]` table of a fixture whose server binds `port`.
fn server_table(port: u16) -> String {
    format!("{PROBES_DISABLED}[server]\ntimeouts.idle = \"60s\"\nport = {port}\n")
}

/// Makes the workspace at `root` a repository whose first index build outlasts the stops
/// below. The commit holds the small workspace alone, so its server serves through the
/// repository's election and builds each workspace on its first request. The large fixture
/// comes after it and stays untracked: the index reads the files of the worktree, and
/// Git has no thousands of files to store.
fn slow_first_build_repository(root: &Path) -> TestResult {
    rift_history::fixture::init(root);
    rift_history::fixture::commit_all(root, "add the workspace");
    write_large_fixture(root)
}

/// Longest wait for one request that builds a workspace before it answers.
const WORKSPACE_BUILD_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Lists the served tools of the workspace `serving` names: its first request, which
/// builds the workspace and starts its first index build. Answers the raw HTTP answer.
fn admit_workspace(serving: &ServerLock) -> TestResult<String> {
    let body = serde_json::to_vec(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {},
    }))?;
    let head = format!(
        "POST /api/mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
         Content-Length: {length}\r\nConnection: close\r\n\r\n",
        port = serving.port,
        token = serving.token,
        length = body.len()
    );
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, serving.port));
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(WORKSPACE_BUILD_REQUEST_TIMEOUT))?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    stream.write_all(head.as_bytes())?;
    stream.write_all(&body)?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

/// When a status request without an answer is reported as hung. The server answers it while
/// it builds its first index, so a loaded machine is slow here. No measure of speed.
const STATUS_HUNG: Duration = Duration::from_secs(30);

/// The `/api/status` document of the server `serving` names.
fn server_status(serving: &ServerLock) -> TestResult<serde_json::Value> {
    let head = format!(
        "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\
         Connection: close\r\n\r\n",
        port = serving.port,
        token = serving.token,
    );
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, serving.port));
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
    stream.set_read_timeout(Some(STATUS_HUNG))?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    stream.write_all(head.as_bytes())?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    answer_body(&answer)
}

/// Admits the workspace `serving` names, then requires its first index build in progress.
fn require_first_build_running(serving: &ServerLock) -> TestResult {
    let admitted = admit_workspace(serving)?;
    assert!(
        admitted.starts_with("HTTP/1.1 200"),
        "the server answers its first request: {admitted}"
    );
    let status = server_status(serving)?;
    assert_eq!(
        status["index"]["indexing"], true,
        "the first index build still runs: {status}"
    );
    Ok(())
}

/// A stop ends the first index build and releases the serving process within the stop wait.
#[test]
fn stop_during_the_first_index_build_finishes_within_the_stop_timeout() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    slow_first_build_repository(root)?;
    require_success(&rift(root, &["server", "start"])?, "start")?;
    let first = serving_document(root).ok_or("the started server serves")?;
    require_first_build_running(&first)?;

    let began = std::time::Instant::now();
    let stopped = rift(root, &["server", "stop"])?;
    let took = began.elapsed();
    require_success(&stopped, "stop during the first build")?;
    assert!(reports_stopped(&stopped), "{:?}", stdout_of(&stopped));
    assert!(took < STOP_WAIT_MAX, "the stop took {took:?}");
    assert!(
        !probe(root).election_held(),
        "a reported stop released the election"
    );
    wait_until_port_refuses(first.port)?;
    failure_window.passed();
    Ok(())
}

/// A restart ends the first index build within the stop wait and applies the new port.
#[test]
fn restart_during_the_first_index_build_finishes_within_the_stop_timeout() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    slow_first_build_repository(root)?;
    require_success(&rift(root, &["server", "start"])?, "start")?;
    let first = serving_document(root).ok_or("the started server serves")?;
    require_first_build_running(&first)?;

    let port = assigned_port()?;
    fs::write(root.join("rift.toml"), server_table(port))?;
    let began = std::time::Instant::now();
    let restarted = rift(root, &["server", "restart"])?;
    let took = began.elapsed();
    require_success(&restarted, "restart during the first build")?;
    assert!(took < STOP_WAIT_MAX, "the restart took {took:?}");
    let second = serving_document(root).ok_or("the restarted server serves")?;
    assert_ne!(
        second.pid, first.pid,
        "a new process serves after the restart"
    );
    assert_eq!(
        second.port, port,
        "the restart applies the new [server] port"
    );
    assert_eq!(second.server.port, Some(port), "{:?}", second.server);
    require_first_build_running(&second)?;
    failure_window.passed();
    Ok(())
}

/// A config restart ends the first index build within the stop wait, reports its progress,
/// and starts a new server with the written value.
#[test]
fn config_set_during_the_first_index_build_finishes_within_the_stop_timeout() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    slow_first_build_repository(root)?;
    require_success(&rift(root, &["server", "start"])?, "start")?;
    let first = serving_document(root).ok_or("the started server serves")?;
    require_first_build_running(&first)?;

    // Collection starts with the first read of the index, so a search begins the build. Its
    // answer is not read: the restart below ends it.
    let (port, token) = (first.port, first.token.clone());
    let _search = std::thread::spawn(move || symbol_request(port, &token, "entry", "lib.rs").ok());

    // Discovery supplies the total used by the percentage line. Do not wait for a
    // particular percentage: preparation advances between status and config set.
    let deadline = std::time::Instant::now() + STOP_WAIT_MAX;
    loop {
        let status = server_status(&first)?;
        assert_eq!(status["index"]["indexing"], true, "{status}");
        if status["index"]["prepared"].as_u64().is_some()
            && status["index"]["total"]
                .as_u64()
                .is_some_and(|total| total > 0)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "discovery did not finish: {status}"
        );
        std::thread::sleep(POLL_INTERVAL);
    }
    let began = std::time::Instant::now();
    let restarted = rift(root, &["config", "set", "server.limits.cpu", "5"])?;
    let took = began.elapsed();
    require_success(&restarted, "config restart during the first build")?;
    assert!(took < STOP_WAIT_MAX, "the config restart took {took:?}");
    let second = serving_document(root).ok_or("the restarted server serves")?;
    assert_ne!(
        second.pid, first.pid,
        "the config write replaces the process"
    );
    assert_eq!(second.server.limits.cpu, 5, "{:?}", second.server);
    assert_eq!(rift_server::load_configuration(root)?.server.limits.cpu, 5);

    let text = stdout_of(&restarted);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 5, "{text}");
    assert_eq!(
        lines[0],
        harness::status_text(&format!(
            "✨ configuration written: {}",
            harness::printed_path(&root.join("rift.toml"))?
        )),
        "{text}"
    );
    assert_eq!(
        lines[1],
        harness::status_text(
            "⏳ Restarting the rift server, so that it uses server.limits.cpu = 5"
        ),
        "{text}"
    );
    let percentage = lines[2]
        .strip_prefix(harness::status_text("✋ Index build stopped at ").as_str())
        .and_then(|line| line.strip_suffix("%; the new server starts it again"))
        .ok_or_else(|| format!("the stopped build reports its percentage: {text}"))?
        .parse::<u64>()?;
    assert!(percentage <= 100, "{text}");
    assert_eq!(
        lines[3],
        harness::status_text("🛑 rift server stopped"),
        "{text}"
    );
    assert_eq!(
        lines[4],
        harness::status_text(&format!(
            "🚀 rift server listening on 127.0.0.1:{} (pid {})",
            second.port, second.pid
        )),
        "{text}"
    );
    require_first_build_running(&second)?;
    failure_window.passed();
    Ok(())
}

#[cfg(unix)]
#[test]
fn stop_ends_a_server_that_holds_the_election_and_published_nothing() -> TestResult {
    // A server still starting holds the election and has no document, so no stop route:
    // the stop reaches its process through the election record. The holder here is a
    // rift server process serving another folder, named by a held election that never
    // publishes.
    let holder_directory = workspace()?;
    let _holder_cleanup = StopOnDrop::new(holder_directory.path());
    let mut holder = rift_command()?
        .args(["server", "start", "--foreground"])
        .current_dir(holder_directory.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let holder_stderr = StderrWatch::spawn(&mut holder, FOREGROUND_LABEL)?;
    wait_for_foreground_server(holder_directory.path(), &mut holder, &holder_stderr)?;

    let directory = workspace()?;
    let root = directory.path();
    let failure_window = harness::FailureWindow::begin(root);
    let election = rift_mcp::claim(root)?;
    let state_directory = root.join(".rift");
    fs::write(state_directory.join("server.pid"), holder.id().to_string())?;
    assert!(matches!(probe(root), ServerPresence::Starting));
    let status = rift(root, &["server", "status"])?;
    assert!(
        stdout_of(&status).contains(&holder.id().to_string()),
        "status names the starting process: {:?}",
        stdout_of(&status)
    );

    let stop_began = std::time::Instant::now();
    let stopped = rift(root, &["server", "stop"])?;
    let stop_took = stop_began.elapsed();
    require_success(&stopped, "stop of a starting server")?;
    assert!(reports_stopped(&stopped), "{:?}", stdout_of(&stopped));
    assert!(stop_took < STOP_WAIT_MAX, "the stop took {stop_took:?}");
    let status = wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the starting server's process to exit",
        || exited(&mut holder),
    )?;
    assert!(
        status.success(),
        "the signalled server stops cleanly: {status:?}"
    );
    drop(election);
    holder_stderr.finished()?;
    failure_window.passed();
    Ok(())
}

/// `server.json` of a server that hangs is deleted, alone and with `server.pid`, so nothing
/// writes it again. A stop finds the process through `server.pid` or its machine registration,
/// and the next start serves again.
#[cfg(unix)]
#[test]
fn stop_ends_a_hanging_server_whose_files_were_deleted() -> TestResult {
    for deleted in [&["server.json"][..], &["server.json", "server.pid"]] {
        stop_ends_a_server_without(deleted)?;
    }
    Ok(())
}

/// A server the test stops with SIGSTOP. Dropping this kills it: no stop finds it once its
/// files are gone, and it never reaches its idle limit.
#[cfg(unix)]
struct HangingServer(Child);

#[cfg(unix)]
impl Drop for HangingServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Stops a hanging server that lost the `deleted` files, then starts and stops the next one.
#[cfg(unix)]
fn stop_ends_a_server_without(deleted: &[&str]) -> TestResult {
    use nix::sys::signal::{Signal, kill};
    use std::os::unix::process::ExitStatusExt as _;

    let home = tempfile::tempdir()?;
    let variables = [(
        "HOME",
        home.path().to_str().ok_or("temporary home is UTF-8")?,
    )];
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let (serving, _, stderr) = start_foreground_server_with(root, &variables)?;
    let mut serving = HangingServer(serving);
    wait_for(GONE_POLL_ATTEMPT_COUNT, "the server to register", || {
        listed(root, home.path())
            .ok()
            .filter(|listing| !listed_paths(listing).is_empty())
    })?;
    let process = nix::unistd::Pid::from_raw(i32::try_from(serving.0.id())?);
    kill(process, Signal::SIGSTOP)?;
    for file in deleted {
        fs::remove_file(root.join(".rift").join(file))?;
    }

    let stopped = rift_with_variables(root, &["server", "stop"], &variables)?;
    require_success(&stopped, "stop of a server whose files were deleted")?;
    assert!(reports_stopped(&stopped), "{:?}", stdout_of(&stopped));
    let status = wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the server's process to exit",
        || exited(&mut serving.0),
    )?;
    assert_eq!(
        status.signal(),
        Some(Signal::SIGKILL as i32),
        "a process that hangs is killed: {status:?}"
    );
    stderr.finished()?;

    let started = rift_with_variables(root, &["server", "start"], &variables)?;
    require_success(&started, "start after the stop")?;
    let stopped = rift_with_variables(root, &["server", "stop"], &variables)?;
    require_success(&stopped, "stop")?;
    failure_window.passed();
    Ok(())
}

/// `git init` runs in the folder of a running server, and a stop follows at once. The stop
/// ends that server, and none comes up in the repository.
#[test]
fn a_stop_after_git_init_ends_the_server_of_the_folder() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let (mut serving, _, stderr) = start_foreground_server_with(root, &[])?;

    rift_history::fixture::init(root);
    let stopped = rift(root, &["server", "stop"])?;
    require_success(&stopped, "stop after git init")?;
    let status = wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the server's process to exit",
        || exited(&mut serving),
    )?;
    assert!(status.success(), "the server stops cleanly: {status:?}");
    stderr.finished()?;

    // A replacement already on its way finds the mark of the stop and ends.
    std::thread::sleep(Duration::from_secs(3));
    wait_for(START_POLL_ATTEMPT_COUNT, "no server to come up", || {
        (!probe(root).election_held()).then_some(())
    })?;
    failure_window.passed();
    Ok(())
}

/// The `--json` document of `rift server status` in `root`.
fn status_document(root: &Path) -> TestResult<serde_json::Value> {
    let status = rift(root, &["server", "status", "--json"])?;
    require_success(&status, "status")?;
    Ok(serde_json::from_slice(&status.stdout)?)
}

/// `server.json` of a repository's running server is deleted. The server writes it again, so a
/// start answers with that server, and `status` and `list` name it.
#[test]
fn a_server_whose_lock_document_was_deleted_is_found_again() -> TestResult {
    let home = tempfile::tempdir()?;
    let home_path = home.path().to_str().ok_or("temporary home is UTF-8")?;
    let variables = [("HOME", home_path), ("USERPROFILE", home_path)];
    let directory = workspace()?;
    let root = directory.path();
    rift_history::fixture::init(root);
    rift_history::fixture::commit_all(root, "add the workspace");
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let started = rift_with_variables(root, &["server", "start"], &variables)?;
    require_success(&started, "start")?;
    let serving = listening_facts(&stdout_of(&started))?;

    let document = root.join(".git").join(".rift").join(SERVER_LOCK_FILE_NAME);
    let published = fs::read(&document)?;
    fs::remove_file(&document)?;
    let found = rift_with_variables(root, &["server", "start"], &variables)?;
    require_success(&found, "start beside the server without its file")?;
    assert_eq!(listening_facts(&stdout_of(&found))?, serving);
    assert_eq!(fs::read(&document)?, published);
    let status = status_document(root)?;
    assert_eq!(status["outcome"], "serving", "{status}");
    assert_eq!(status["pid"], serving.1, "{status}");
    let listing = listed(root, home.path())?;
    assert_eq!(listed_paths(&listing), [root.canonicalize()?], "{listing}");

    let stopped = rift_with_variables(root, &["server", "stop"], &variables)?;
    require_success(&stopped, "stop")?;
    assert!(!document.exists(), "a stopped server writes no document");
    failure_window.passed();
    Ok(())
}

/// The whole state folder of a repository's running server is gone. The server leaves, and
/// `status` names the one that replaces it, although no client asks for a server.
///
/// Windows keeps the folder of an open file in place.
#[cfg(unix)]
#[test]
fn a_server_whose_state_folder_is_gone_is_replaced() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    rift_history::fixture::init(root);
    rift_history::fixture::commit_all(root, "add the workspace");
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let started = rift(root, &["server", "start"])?;
    require_success(&started, "start")?;
    let (_, first) = listening_facts(&stdout_of(&started))?;

    let git = root.join(".git");
    fs::rename(git.join(".rift"), git.join("aside"))?;
    let replaced = wait_for(START_POLL_ATTEMPT_COUNT, "another server to serve", || {
        status_document(root)
            .ok()
            .filter(|status| status["outcome"] == "serving")
    })?;
    assert_ne!(replaced["pid"], first, "{replaced}");

    require_success(&rift(root, &["server", "stop"])?, "stop")?;
    failure_window.passed();
    Ok(())
}

/// A repository fixture: the [`workspace`] committed in a main worktree, and a linked
/// worktree of it below the second folder, whose `lib.rs` declares two more functions.
fn repository_with_linked_worktree() -> TestResult<(tempfile::TempDir, tempfile::TempDir, PathBuf)>
{
    let directory = workspace()?;
    let main = directory.path();
    rift_history::fixture::init(main);
    rift_history::fixture::commit_all(main, "add the workspace");
    let parent = tempfile::tempdir()?;
    let linked = parent.path().join("linked");
    rift_history::fixture::git(
        main,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().ok_or("temporary path is UTF-8")?,
        ],
    );
    fs::write(
        linked.join("lib.rs"),
        "pub fn beacon() {}\npub fn lantern() {}\npub fn mirror() {}\n",
    )?;
    Ok((directory, parent, linked))
}

#[test]
fn server_start_checks_both_worktrees_before_reporting_a_listener() -> TestResult {
    let (main, _parent, linked) = repository_with_linked_worktree()?;
    let root = main.path();
    let _cleanup = StopOnDrop::new(root);
    let refuse = |folder: &Path, foreground: bool| -> TestResult {
        let path = folder.join("rift.toml");
        let saved = fs::read(&path).ok();
        fs::write(&path, "[server]\nnum_worker = 2\n")?;
        let mut arguments = vec!["server", "start", "--json"];
        if foreground {
            arguments.push("--foreground");
        }
        let answer = rift(&linked, &arguments)?;
        match saved {
            Some(original) => fs::write(&path, original)?,
            None => fs::remove_file(&path)?,
        }
        assert!(!answer.status.success(), "{answer:?}");
        let failure: serde_json::Value = serde_json::from_slice(&answer.stderr)?;
        assert_eq!(
            failure["error"]["path"],
            folder
                .canonicalize()?
                .join("rift.toml")
                .to_string_lossy()
                .as_ref(),
            "{failure}"
        );
        assert_eq!(failure["error"]["key"], "server.num_worker");
        Ok(())
    };
    refuse(&linked, false)?;
    refuse(root, false)?;
    require_success(&rift(root, &["server", "start"])?, "valid main worktree")?;
    for folder in [&linked, root] {
        refuse(folder, false)?;
        refuse(folder, true)?;
    }
    Ok(())
}

/// A server that replaces a restarting one ends again when a stop was asked before it held
/// the election, and a server started on request clears that mark.
#[test]
fn a_replacement_server_ends_after_an_asked_stop() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let state = rift_mcp::repository::serving_state_directory(root);
    fs::create_dir_all(&state)?;
    rift_mcp::mark_stop(&state).finish()?;

    let mut replacement = rift_command()?
        .args(["server", "start", "--foreground", "--replacement"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let status = wait_for(START_POLL_ATTEMPT_COUNT, "the replacement to end", || {
        exited(&mut replacement)
    });
    if status.is_err() {
        let _ = replacement.kill();
        let _ = replacement.wait();
    }
    assert!(
        status?.success(),
        "the replacement stops like a stopped server"
    );
    assert!(matches!(probe(root), ServerPresence::Absent));

    let _guard = StopOnDrop::new(root);
    require_success(&rift(root, &["server", "start"])?, "start after the stop")?;
    assert!(
        !rift_mcp::stop_marked(&state),
        "an asked start clears the mark"
    );
    Ok(())
}

/// A stop asked while the server restarts itself for an edited `rift.toml` leaves no server.
#[test]
fn a_stop_right_after_a_startup_edit_leaves_no_server() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    rift_history::fixture::init(root);
    rift_history::fixture::commit_all(root, "add the workspace");
    let _guard = StopOnDrop::new(root);
    require_success(&rift(root, &["server", "start"])?, "start")?;
    let first = serving_document(root).ok_or("the server serves")?;

    let file = root.join("rift.toml");
    let text = fs::read_to_string(&file)?;
    fs::write(&file, format!("{text}limits.cpu = 3\n"))?;
    // The restart begins with the retired document: the stop below meets it.
    wait_for(START_POLL_ATTEMPT_COUNT, "the restart to begin", || {
        serving_document(root)
            .is_none_or(|serving| serving.pid != first.pid)
            .then_some(())
    })?;
    require_success(&rift(root, &["server", "stop"])?, "stop during the restart")?;

    // A replacement on its way finds the mark and ends.
    std::thread::sleep(Duration::from_secs(2));
    wait_for(START_POLL_ATTEMPT_COUNT, "the replacement to end", || {
        (!probe(root).election_held()).then_some(())
    })?;
    // On a slow machine the replacement claims only now, and still ends by itself.
    std::thread::sleep(Duration::from_secs(1));
    wait_for(START_POLL_ATTEMPT_COUNT, "no server to come back", || {
        (!probe(root).election_held()).then_some(())
    })?;
    Ok(())
}

/// `rift index sync` in a linked worktree runs on the server the main worktree started:
/// the one process indexes the linked worktree's own tree, and no second server starts.
#[test]
fn a_sync_in_a_linked_worktree_runs_on_the_server_the_main_worktree_started() -> TestResult {
    let (directory, _parent, linked) = repository_with_linked_worktree()?;
    let main = directory.path();
    let _cleanup = StopOnDrop::new(main);
    let failure_window = harness::FailureWindow::begin(main);
    let started = rift(main, &["server", "start"])?;
    require_success(&started, "start in the main worktree")?;
    let (_, pid) = listening_facts(&stdout_of(&started))?;

    let synced = rift(&linked, &["index", "sync", "--json"])?;
    require_success(&synced, "sync in the linked worktree")?;

    let document: serde_json::Value = serde_json::from_slice(&synced.stdout)?;
    assert_eq!(document["outcome"], "synced", "{document}");
    let serving = serving_document(&linked).ok_or("the linked worktree has a server")?;
    assert_eq!(serving.pid, pid, "the main worktree's process serves it");
    let main_synced = rift(main, &["index", "sync", "--json"])?;
    require_success(&main_synced, "sync in the main worktree")?;
    let main_document: serde_json::Value = serde_json::from_slice(&main_synced.stdout)?;
    assert_eq!(
        document["symbols"].as_u64(),
        main_document["symbols"].as_u64().map(|symbols| symbols + 2),
        "the linked worktree's sync counts its two added declarations: {document} beside \
         {main_document}"
    );
    let stopped = rift(&linked, &["server", "stop"])?;
    require_success(&stopped, "stop from the linked worktree")?;
    assert!(
        serving_document(main).is_none(),
        "the stop reached the one process"
    );
    failure_window.passed();
    Ok(())
}

/// `rift server status` names the worktrees the server holds against its limit and how many
/// are indexed, once a sync in a linked worktree indexed it.
#[test]
fn status_counts_the_held_and_indexed_worktrees() -> TestResult {
    let (directory, _parent, linked) = repository_with_linked_worktree()?;
    let main = directory.path();
    let _cleanup = StopOnDrop::new(main);
    let failure_window = harness::FailureWindow::begin(main);
    require_success(&rift(main, &["server", "start"])?, "start")?;
    require_success(
        &rift(&linked, &["index", "sync"])?,
        "sync in the linked worktree",
    )?;
    let status = rift(main, &["server", "status"])?;
    require_success(&status, "status")?;
    let text = stdout_of(&status);
    let line = text
        .lines()
        .find(|line| line.starts_with("Worktrees: "))
        .ok_or_else(|| format!("the status names the worktrees: {text}"))?;
    let counts = regex::Regex::new(r"^Worktrees: \d+ held of \d+, \d+/2 indexed")?;
    assert!(counts.is_match(line), "{line}");
    assert!(line.contains("held of 16,"), "{line}");
    let json = rift(main, &["server", "status", "--json"])?;
    let document: serde_json::Value = serde_json::from_slice(&json.stdout)?;
    assert!(text.contains("Memory: "), "{text}");
    assert!(
        document["memory_bytes"]
            .as_u64()
            .is_some_and(|used| used > 0),
        "{document}"
    );
    assert_eq!(document["memory_limit_bytes"], 4_u64 << 30);
    assert_eq!(document["worktrees"]["total"], 2, "{document}");
    assert_eq!(document["worktrees"]["limit"], 16, "{document}");
    failure_window.passed();
    Ok(())
}

/// `rift server list --json` run with `home` as the home folder.
fn listed(root: &Path, home: &Path) -> TestResult<serde_json::Value> {
    let home = home.to_str().ok_or("temporary home is UTF-8")?;
    let output = rift_with_variables(
        root,
        &["server", "list", "--json"],
        &[("HOME", home), ("USERPROFILE", home)],
    )?;
    require_success(&output, "server list")?;
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// The roots a listing names.
fn listed_paths(listing: &serde_json::Value) -> Vec<PathBuf> {
    listing["servers"]
        .as_array()
        .map(|servers| {
            servers
                .iter()
                .filter_map(|server| server["path"].as_str().map(PathBuf::from))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn list_names_every_serving_server_and_drops_stopped_and_killed_ones() -> TestResult {
    let home = tempfile::tempdir()?;
    let home_text = home.path().to_str().ok_or("temporary home is UTF-8")?;
    let variables = [("HOME", home_text), ("USERPROFILE", home_text)];
    let first = workspace()?;
    let second = workspace()?;
    let _first_cleanup = StopOnDrop::new(first.path());
    let _second_cleanup = StopOnDrop::new(second.path());
    for root in [first.path(), second.path()] {
        let started = rift_with_variables(root, &["server", "start"], &variables)?;
        require_success(&started, "start")?;
    }
    let listing = listed(first.path(), home.path())?;
    assert_eq!(listing["command"], "server list");
    assert_eq!(listing["outcome"], "servers");
    let paths = listed_paths(&listing);
    for root in [first.path(), second.path()] {
        assert!(paths.contains(&root.canonicalize()?), "{listing}");
    }
    for server in listing["servers"].as_array().ok_or("servers")? {
        assert!(
            server["pid"].as_u64().is_some_and(|pid| pid > 0),
            "{server}"
        );
        assert!(
            server["port"].as_u64().is_some_and(|port| port >= 1_024),
            "{server}"
        );
        assert!(server["tasks"]["idle"].is_u64(), "{server}");
        assert!(
            server["disk_bytes"].as_u64().is_some_and(|bytes| bytes > 0),
            "{server}"
        );
        assert!(server["state_paths"].is_array(), "{server}");
    }

    require_success(&rift(first.path(), &["server", "stop"])?, "stop")?;
    let killed: ServerLock = serde_json::from_slice(&fs::read(document_path(second.path()))?)?;
    let status = Command::new(if cfg!(windows) { "taskkill" } else { "kill" })
        .args(if cfg!(windows) {
            vec!["/F".to_owned(), "/PID".to_owned(), killed.pid.to_string()]
        } else {
            vec!["-9".to_owned(), killed.pid.to_string()]
        })
        .status()?;
    assert!(status.success(), "the server process is killed");
    wait_until_port_refuses(killed.port)?;
    let listing = listed(first.path(), home.path())?;
    let paths = listed_paths(&listing);
    assert!(
        !paths.contains(&first.path().canonicalize()?),
        "a stopped server is not listed: {listing}"
    );
    assert!(
        !paths.contains(&second.path().canonicalize()?),
        "a killed server is not listed: {listing}"
    );
    let registry = home.path().join(".rift").join("servers");
    assert_eq!(
        fs::read_dir(&registry)?.count(),
        0,
        "the stale registration is removed"
    );
    Ok(())
}

#[test]
fn direct_http_stays_all_with_text_content_structured_content_and_output_schemas() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let started = rift(root, &["server", "start"])?;
    require_success(&started, "start before the direct HTTP calls")?;
    let serving = serving_document(root).ok_or("the started server must publish its document")?;

    let listed = answer_body(&mcp_request(
        serving.port,
        &serving.token,
        "tools/list",
        &serde_json::json!({}),
    )?)?;
    let tools = listed["result"]["tools"]
        .as_array()
        .ok_or("tools/list must carry a tools array")?;
    assert!(!tools.is_empty(), "{listed}");
    assert!(
        tools.iter().all(|tool| tool["outputSchema"].is_object()),
        "direct HTTP must list the output schema of every tool: {listed}"
    );

    let result = wait_for(START_POLL_ATTEMPT_COUNT, "a completed symbol read", || {
        let answer = symbol_request(serving.port, &serving.token, "beacon", "lib.rs").ok()?;
        let result = answer_body(&answer).ok()?["result"].clone();
        result["structuredContent"].is_object().then_some(result)
    })?;
    let text = result["content"][0]["text"].as_str();
    assert!(
        text.is_some_and(|text| !text.is_empty()),
        "direct HTTP must return a non-empty text block: {result}"
    );
    failure_window.passed();
    Ok(())
}

#[test]
fn a_stopped_server_reopens_its_database_for_search() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    fs::write(
        root.join("notes.md"),
        "amber canoe velvet: persistent lexical content\n",
    )?;
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let (mut child, serving, stderr) = start_foreground_server(root)?;
    let first = wait_for_lexical_content_hit(
        serving.port,
        &serving.token,
        "amber canoe velvet",
        "notes.md",
    )?;
    let first = lexical_hit_with_validated_view("first", serving.port, &serving.token, first)?;

    stop_foreground_server(root, &mut child, &stderr)?;
    wait_until_port_refuses(serving.port)?;

    let (mut child, reopened, stderr) = start_foreground_server(root)?;
    assert_ne!(reopened.pid, serving.pid, "reopen must elect a new process");
    let second = wait_for_lexical_content_hit(
        reopened.port,
        &reopened.token,
        "amber canoe velvet",
        "notes.md",
    )?;
    let second =
        lexical_hit_with_validated_view("reopened", reopened.port, &reopened.token, second)?;
    assert_eq!(second, first, "reopen must preserve the lexical search hit");

    stop_foreground_server(root, &mut child, &stderr)?;
    wait_until_port_refuses(reopened.port)?;
    failure_window.passed();
    Ok(())
}

fn lexical_hit_with_validated_view(
    phase: &str,
    port: u16,
    token: &str,
    hit: (serde_json::Value, serde_json::Value),
) -> TestResult<rift_protocol::read::SourceUnitSpan> {
    let (row, original) = hit;
    let _ = (phase, port, token, original);
    assert_eq!(query::literal(&row, "path")?, "notes.md");
    assert_eq!(query::literal(&row, "target")?, "documentation");
    assert_eq!(query::literal(&row, "matched_by")?, "content");
    let span = rift_protocol::read::SourceUnitSpan {
        unit: rift_protocol::read::SourceAddress::parse(
            "rift://source?namespace=local&path=notes.md",
        )?,
        range: rift_protocol::read::TextRange {
            start: query::literal(&row, "start")?.parse()?,
            end: query::literal(&row, "end")?.parse()?,
        },
    };
    Ok(span)
}

#[test]
fn foreground_start_serves_until_stopped_and_exits_cleanly() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let mut child = rift_command()?
        .args(["server", "start", "--foreground"])
        .envs(SERVER_LOG_VARIABLES)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = StderrWatch::spawn(&mut child, FOREGROUND_LABEL)?;
    let serving = wait_for_foreground_server(root, &mut child, &stderr)?;
    assert_eq!(serving.pid, child.id(), "the child itself must serve");

    // The stop requires the clean exit; the listening line stays in the piped stdout.
    stop_foreground_server(root, &mut child, &stderr)?;
    let output = child.wait_with_output()?;
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("rift server listening on 127.0.0.1:"),
        "the foreground server prints its listening line"
    );
    failure_window.passed();
    Ok(())
}

/// Connects a client to `port` that holds its request open: a request line and headers
/// whose end never arrives, as an MCP client in the middle of a request holds its
/// connection.
fn connected_client(port: u16) -> TestResult<TcpStream> {
    let mut client = TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        CONNECT_TIMEOUT,
    )?;
    client.write_all(b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\n")?;
    Ok(client)
}

/// Requires the server to have ended `client`'s connection: a read finds the end of the
/// stream or a reset, not a connection still waiting for the rest of its request.
fn require_connection_ended(mut client: TcpStream) -> TestResult {
    client.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    let mut answer = Vec::new();
    match client.read_to_end(&mut answer) {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            Err("the stopped server left the client's connection open".into())
        }
        Ok(_) | Err(_) => Ok(()),
    }
}

/// A stop does not wait on connected clients: with a client holding a request open, the
/// stop command succeeds, the server exits cleanly inside the stop bound, and the client's
/// connection ends.
#[test]
fn stop_with_a_connected_client_ends_its_connection_and_exits_cleanly() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let (mut child, serving, stderr) = start_foreground_server(root)?;
    let client = connected_client(serving.port)?;
    stop_foreground_server(root, &mut child, &stderr)?;
    require_connection_ended(client)?;
    assert!(
        !document_path(root).exists(),
        "the stop retires server.json; server.json: {}",
        document_text(root)
    );
    failure_window.passed();
    Ok(())
}

/// A restart with a connected client stops the server without a failed stage, starts a
/// new one that answers, and ends the client's connection to the old one.
#[test]
fn restart_with_a_connected_client_starts_a_server_that_answers() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let started = rift(root, &["server", "start"])?;
    require_success(&started, "start")?;
    let first = serving_document(root).ok_or("probe must report the started server")?;
    let client = connected_client(first.port)?;

    let restarted = rift(root, &["server", "restart"])?;
    require_success(&restarted, "restart with a connected client")?;
    let stdout = stdout_of(&restarted);
    assert!(
        stdout.contains("rift server stopped") && stdout.contains("rift server listening on"),
        "{stdout:?}"
    );
    require_connection_ended(client)?;
    let second = serving_document(root).ok_or("probe must report the restarted server")?;
    assert_ne!(
        second.pid, first.pid,
        "a new process serves after the restart"
    );
    search_request(second.port, &second.token, "beacon")?;

    let records = stored_records(root)?;
    let failed_stage = records
        .lines()
        .find(|line| line.contains("stop stage ended") && line.contains("outcome=error"));
    assert!(
        failed_stage.is_none(),
        "the stop of the first server failed no stage: {failed_stage:?}"
    );
    failure_window.passed();
    Ok(())
}

/// A foreground server that has printed its listening line, with the stdout it prints on.
///
/// The reader stays open until the process leaves: the server prints its outcome line as
/// it exits, and a closed stdout would fail that write.
#[cfg(unix)]
struct ListeningForeground {
    child: std::process::Child,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

#[cfg(unix)]
impl ListeningForeground {
    /// Starts a foreground server in `root` with `variables` added to the inherited
    /// environment, and returns once it has printed its listening line: the server installs
    /// its stop signal handlers before it prints that line.
    fn start(root: &Path, variables: &[(String, String)]) -> TestResult<Self> {
        use std::io::BufRead as _;

        let mut child = rift_command()?
            .args(["server", "start", "--foreground"])
            .envs(SERVER_LOG_VARIABLES)
            .envs(variables.iter().map(|(name, value)| (name, value)))
            .current_dir(root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let serving = wait_for(START_POLL_ATTEMPT_COUNT, "the foreground server", || {
            published_foreground_document(root, child.id())
        })?;
        assert_eq!(serving.pid, child.id(), "the child itself must serve");
        let stdout = child
            .stdout
            .take()
            .ok_or("the foreground server's stdout is piped")?;
        let mut stdout = std::io::BufReader::new(stdout);
        let mut listening = String::new();
        stdout.read_line(&mut listening)?;
        assert!(
            listening.contains("rift server listening on 127.0.0.1:"),
            "the foreground server prints its listening line first: {listening:?}"
        );
        Ok(Self { child, stdout })
    }

    /// Sends SIGTERM, waits for the process to leave, and returns its status, the time it
    /// took, and everything it wrote to stderr.
    fn terminate(mut self) -> TestResult<(std::process::ExitStatus, Duration, String)> {
        use nix::sys::signal::{Signal, kill};
        use nix::unistd::Pid;

        let pid = Pid::from_raw(i32::try_from(self.child.id())?);
        let signalled = std::time::Instant::now();
        kill(pid, Signal::SIGTERM)?;
        let status = wait_for(
            GONE_POLL_ATTEMPT_COUNT,
            "the signalled foreground server to exit",
            || self.child.try_wait().ok().flatten(),
        )?;
        let elapsed = signalled.elapsed();
        let mut stdout = String::new();
        self.stdout.read_to_string(&mut stdout)?;
        let output = self.child.wait_with_output()?;
        Ok((
            status,
            elapsed,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    }
}

#[cfg(unix)]
#[test]
fn sigterm_stops_a_foreground_server_through_its_stop() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let server = ListeningForeground::start(root, &[])?;
    let (status, elapsed, stderr) = server.terminate()?;

    assert!(
        status.success(),
        "SIGTERM runs the stop, and the process exits cleanly: {status:?}"
    );
    assert!(
        elapsed <= STOP_EXIT_BOUND,
        "a signalled server exits inside the stop bound: elapsed={elapsed:?}, bound={STOP_EXIT_BOUND:?}"
    );
    let stop_line = stop_line_of(&stderr)?;
    assert!(
        stop_line
            .split_whitespace()
            .any(|field| field == "outcome=ok"),
        "the engines and the index supervisor join inside the budget: {stop_line}"
    );
    assert!(
        !document_path(root).exists(),
        "the stop retires server.json"
    );
    failure_window.passed();
    Ok(())
}

/// The batch processor's and the metric reader's export interval the export tests set: ten
/// minutes, so no scheduled export runs while the server serves and only the stop's final
/// flush sends.
const EXPORT_INTERVAL_PAST_THE_TEST_MS: &str = "600000";

#[cfg(unix)]
fn test_collector_endpoint() -> TestResult<String> {
    const VARIABLE: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
    std::env::var(VARIABLE).map_err(|error| {
        let reason = match error {
            std::env::VarError::NotPresent => "is unset",
            std::env::VarError::NotUnicode(_) => "contains invalid Unicode",
        };
        format!("{VARIABLE} {reason}. Run the suite with `just test`.").into()
    })
}

/// Routes traces and metrics to `endpoint` for the final flush and logs to `collector`.
#[cfg(unix)]
fn export_variables(endpoint: &str, collector: &str) -> Vec<(String, String)> {
    vec![
        (
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT".to_owned(),
            format!("{}/v1/traces", endpoint.trim_end_matches('/')),
        ),
        (
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT".to_owned(),
            format!("{}/v1/metrics", endpoint.trim_end_matches('/')),
        ),
        (
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT".to_owned(),
            format!("{}/v1/logs", collector.trim_end_matches('/')),
        ),
        (
            "OTEL_BSP_SCHEDULE_DELAY".to_owned(),
            EXPORT_INTERVAL_PAST_THE_TEST_MS.to_owned(),
        ),
        (
            "OTEL_METRIC_EXPORT_INTERVAL".to_owned(),
            EXPORT_INTERVAL_PAST_THE_TEST_MS.to_owned(),
        ),
    ]
}

#[cfg(unix)]
fn assert_export_stage_outcome(stderr: &str, expected: &[&str]) {
    assert!(
        stderr.lines().any(|line| {
            line.contains("stop stage ended")
                && line.contains("stage=otlp export")
                && line.contains("phase=traces and metrics")
                && expected.iter().any(|outcome| {
                    line.split_whitespace()
                        .any(|field| field == format!("outcome={outcome}"))
                })
        }),
        "the export stage records outcome {expected:?}: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn sigterm_flushes_the_otlp_export_before_the_process_exits() -> TestResult {
    let collector = test_collector_endpoint()?;
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let server = ListeningForeground::start(root, &export_variables(&collector, &collector))?;
    let (status, elapsed, stderr) = server.terminate()?;

    assert!(
        status.success(),
        "SIGTERM runs the stop, and the process exits cleanly: {status:?}, stderr: {stderr}"
    );
    assert!(
        elapsed <= STOP_EXIT_BOUND,
        "a signalled server flushes and exits inside the stop bound: elapsed={elapsed:?}, bound={STOP_EXIT_BOUND:?}"
    );
    assert_export_stage_outcome(&stderr, &["ok"]);
    failure_window.passed();
    Ok(())
}

/// A stalled collector uses only the remaining stop budget.
///
/// The `otlp export` stage ends `timeout` at `warn`, and the process exits cleanly
/// inside the stop bound.
#[cfg(unix)]
#[test]
fn a_stalled_collector_ends_the_export_stage_timeout_inside_the_stop_bound() -> TestResult {
    let collector = test_collector_endpoint()?;
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let endpoint = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    // Every accepted connection stays open and unread until the test ends.
    std::thread::spawn(move || {
        let held: Vec<_> = listener.incoming().collect();
        drop(held);
    });

    let server = ListeningForeground::start(root, &export_variables(&endpoint, &collector))?;
    let (status, elapsed, stderr) = server.terminate()?;

    assert!(
        status.success(),
        "a stalled collector fails no stop: {status:?}, stderr: {stderr}"
    );
    assert!(
        elapsed <= STOP_EXIT_BOUND,
        "the export stage uses only the remaining stop budget: elapsed={elapsed:?}, bound={STOP_EXIT_BOUND:?}"
    );
    assert_export_stage_outcome(&stderr, &["timeout"]);
    failure_window.passed();
    Ok(())
}

/// A collector that refuses the connection costs at most the remaining stop budget. The
/// exporter retries a refused export three times, 100 ms apart and doubling, so the stage
/// ends `error` when the retries end inside the budget and `timeout` when they do not,
/// both at `warn`, and the process exits cleanly.
#[cfg(unix)]
#[test]
fn a_refused_collector_ends_the_export_stage_error_and_the_stop_cleanly() -> TestResult {
    let collector = test_collector_endpoint()?;
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let refused = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let endpoint = format!("http://127.0.0.1:{}", refused.local_addr()?.port());
    drop(refused);

    let server = ListeningForeground::start(root, &export_variables(&endpoint, &collector))?;
    let (status, elapsed, stderr) = server.terminate()?;

    assert!(
        status.success(),
        "a refused collector fails no stop: {status:?}, stderr: {stderr}"
    );
    assert!(
        elapsed <= STOP_EXIT_BOUND,
        "elapsed={elapsed:?}, bound={STOP_EXIT_BOUND:?}"
    );
    assert_export_stage_outcome(&stderr, &["error", "timeout"]);
    failure_window.passed();
    Ok(())
}

// Native startup regression: https://github.com/volarized/rift/issues/447
#[test]
fn a_stop_after_a_long_serving_span_still_runs_every_stage_inside_its_budget() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let mut child = rift_command()?
        .args(["server", "start", "--foreground"])
        .current_dir(root)
        .envs(SERVER_LOG_VARIABLES)
        .env(
            "OTEL_METRIC_EXPORT_INTERVAL",
            EXPORT_INTERVAL_PAST_THE_TEST_MS,
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = StderrWatch::spawn(&mut child, FOREGROUND_LABEL)?;
    let serving = wait_for_foreground_server(root, &mut child, &stderr)?;
    assert_eq!(serving.pid, child.id(), "the child itself must serve");

    // The server serves past its own stop span before anyone asks it to stop, so a
    // deadline derived at startup would leave every later stage nothing to spend.
    std::thread::sleep(IDLE_SPAN_PAST_STOP_DEADLINE);
    stop_foreground_server(root, &mut child, &stderr)?;

    wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the foreground child to exit",
        || exited(&mut child),
    )?;
    let status = child.wait()?;
    assert!(
        status.success(),
        "a stopped foreground server exits cleanly: {status:?}"
    );
    let stderr = stderr.finished()?;
    let stop_line = stop_line_of(&stderr)?;
    assert!(
        stop_line
            .split_whitespace()
            .any(|field| field == "outcome=ok"),
        "the engines and the index supervisor must join inside the budget: {stop_line}"
    );
    assert!(
        !stderr.contains("outlasted the stop deadline"),
        "the log drain's final flush must get its share of the budget: {stderr}"
    );
    failure_window.passed();
    Ok(())
}

/// A `rustup` on a fixture `PATH` directory, ahead of the inherited `PATH`, whose `body`
/// runs under `sh`; answers the `PATH` value that finds it first.
#[cfg(unix)]
fn fixture_rustup(tools: &Path, body: &str) -> TestResult<String> {
    use std::os::unix::fs::PermissionsExt as _;

    let program = tools.join("rustup");
    fs::write(&program, format!("#!/bin/sh\n{body}"))?;
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
    let inherited = std::env::var_os("PATH").ok_or("the test process has a PATH")?;
    let paths = std::iter::once(tools.to_path_buf()).chain(std::env::split_paths(&inherited));
    std::env::join_paths(paths)?
        .into_string()
        .map_err(|path| format!("the fixture PATH is not UTF-8: {}", path.display()).into())
}

/// The stored records `rift server logs` prints for the workspace, once the server left.
fn stored_records(root: &Path) -> TestResult<String> {
    let printed = rift(root, &["server", "logs"])?;
    require_success(&printed, "read the stored records")?;
    Ok(stdout_of(&printed))
}

/// The stored `stop stage ended` line of `stage`.
#[cfg(unix)]
fn stage_ended_line<'a>(records: &'a str, stage: &str) -> TestResult<&'a str> {
    records
        .lines()
        .find(|line| line.contains("stop stage ended") && line.contains(stage))
        .ok_or_else(|| format!("the store holds no end of the {stage:?} stage: {records}").into())
}

/// A stop that lands while the initial preparation waits on a dependency version probe
/// kills the probe's child: the `index supervisor shutdown` stage ends `ok` with time
/// left, the probe's close records the cancellation, and the store holds the stop's own
/// last record. The fixture `rustup` `exec`s its sleep, so the probe's child is the
/// sleeping process itself.
#[cfg(unix)]
#[test]
fn a_stop_during_a_dependency_probe_kills_the_probe_and_ends_cleanly() -> TestResult {
    let directory = probing_workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let tools = tempfile::tempdir()?;
    let started = tools.path().join("probe-started");
    let path = fixture_rustup(
        tools.path(),
        &format!("printf started > '{}'\nexec sleep 30\n", started.display()),
    )?;
    let (mut child, _serving, stderr) =
        start_foreground_server_with(root, &[("PATH", path.as_str())])?;
    wait_for(
        START_POLL_ATTEMPT_COUNT,
        "the rustup probe to start",
        || started.exists().then_some(()),
    )?;

    stop_foreground_server(root, &mut child, &stderr)?;

    let records = stored_records(root)?;
    let supervisor = stage_ended_line(&records, "index supervisor shutdown")?;
    assert!(supervisor.contains("outcome=ok"), "{supervisor}");
    assert!(
        !supervisor.contains("remaining=0ns"),
        "the stage ends with time left: {supervisor}"
    );
    let probe = records
        .lines()
        .find(|line| {
            line.contains("dependency.probe")
                && line.contains("program=rustup")
                && line.contains("close ")
        })
        .ok_or_else(|| format!("the store holds the probe's close: {records}"))?;
    assert!(probe.contains("close ✗ cancelled"), "{probe}");
    assert!(
        records
            .lines()
            .any(|line| line.ends_with("MCP server stopped")),
        "{records}"
    );
    Ok(())
}

/// A stop that lands while a probe's child left a process holding the probe's output
/// pipes still ends cleanly. The fixture `rustup` starts a background sleep that inherits
/// both pipes, then waits on it: the stop kills the probe's child, the probe stops waiting
/// on the held pipes after its bound, its close records the cancellation, and the
/// `index supervisor shutdown` stage ends `ok` with time left. On Unix the probe runner
/// does not reach the sleep, so the test ends it by the pid the fixture recorded.
#[cfg(unix)]
#[test]
fn a_stop_during_a_probe_whose_child_holds_the_pipes_ends_cleanly() -> TestResult {
    let directory = probing_workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let tools = tempfile::tempdir()?;
    let started = tools.path().join("probe-started");
    let holder = tools.path().join("holder-pid");
    let path = fixture_rustup(
        tools.path(),
        &format!(
            "sleep 30 &\nprintf %s \"$!\" > '{}'\nprintf started > '{}'\nwait\n",
            holder.display(),
            started.display()
        ),
    )?;
    let (mut child, _serving, stderr) =
        start_foreground_server_with(root, &[("PATH", path.as_str())])?;
    let held = wait_for(
        START_POLL_ATTEMPT_COUNT,
        "the rustup probe to start",
        || started.exists().then_some(()),
    )
    .and_then(|()| {
        let stop = rift(root, &["server", "stop"])?;
        let server = wait_for(
            GONE_POLL_ATTEMPT_COUNT,
            "the foreground server to exit",
            || exited(&mut child),
        )?;
        Ok((stop, server))
    });
    // The sleep the fixture left behind is the server's grandchild: end it by the pid it
    // recorded, whatever the stop did.
    if let Some(pid) = fs::read_to_string(&holder)
        .ok()
        .and_then(|pid| pid.trim().parse::<i32>().ok())
    {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    let (stop, _server) = held.map_err(|error| {
        format!(
            "{error}; stderr: {}",
            harness::bounded_tail(&stderr.snapshot())
        )
    })?;
    require_success(&stop, "stop the foreground server")?;

    let records = stored_records(root)?;
    let supervisor = stage_ended_line(&records, "index supervisor shutdown")?;
    assert!(supervisor.contains("outcome=ok"), "{supervisor}");
    assert!(
        !supervisor.contains("remaining=0ns"),
        "the stage ends with time left: {supervisor}"
    );
    let probe = records
        .lines()
        .find(|line| {
            line.contains("dependency.probe")
                && line.contains("program=rustup")
                && line.contains("close ")
        })
        .ok_or_else(|| format!("the store holds the probe's close: {records}"))?;
    assert!(probe.contains("close ✗ cancelled"), "{probe}");
    assert!(
        records
            .lines()
            .any(|line| line.ends_with("MCP server stopped")),
        "{records}"
    );
    Ok(())
}

// Native startup regression: https://github.com/volarized/rift/issues/447
#[test]
fn stop_after_large_workspace_binds_ends_the_process() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    write_large_fixture(root)?;
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let mut child = rift_command()?
        .args(["server", "start", "--foreground"])
        .current_dir(root)
        .envs(SERVER_LOG_VARIABLES)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = StderrWatch::spawn(&mut child, FOREGROUND_LABEL)?;
    let serving = wait_for_foreground_server(root, &mut child, &stderr)?;
    assert_eq!(serving.pid, child.id(), "the child itself must serve");

    // The document appears after HTTP binds, while source preparation can still run.
    // The lane's injected cancellation tests separately prove held transaction abort.
    stop_foreground_server(root, &mut child, &stderr)?;

    // The stop helper already observes CLI completion and process exit within five seconds.
    let status = wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the stopped server's process to exit after the listener binds",
        || exited(&mut child),
    )?;
    assert!(
        status.success(),
        "a stopped foreground server exits cleanly: {status:?}"
    );
    child.wait()?;
    let stderr = stderr.finished()?;
    assert!(
        stderr.contains("MCP server stopped"),
        "serving ended before the process left: {stderr}"
    );
    assert!(
        !document_path(root).exists(),
        "a graceful stop retires server.json; server.json: {}",
        document_text(root)
    );
    failure_window.passed();
    Ok(())
}

/// How long the server's index writes wait for another process's lock in the forced
/// close below: `search.timeouts.database` at its upper bound, longer than the whole stop.
const HELD_INDEX_BUSY_TIMEOUT: &str = "30s";

/// Takes the index write lock and returns it once the worker starts its blocked write.
fn hold_index_write(root: &Path, stderr: &StderrWatch) -> TestResult<rusqlite::Connection> {
    let holder = rusqlite::Connection::open(root.join(".rift").join("index"))?;
    wait_for_initial_trigram_index(&holder)?;

    // Another process takes the index database's write lock, then a source change makes
    // the server write: its `BEGIN IMMEDIATE` waits inside SQLite's busy handler.
    holder.execute_batch("BEGIN IMMEDIATE")?;
    let previous_commits = stderr
        .snapshot()
        .matches("lexical commit committing")
        .count();
    fs::write(
        root.join("lib.rs"),
        "pub fn beacon() {}\npub fn held() {}\n",
    )?;
    // The lane can still be canceled after its start record. Once the index worker
    // starts the transaction itself, it must finish that command before it can stop.
    wait_for(
        START_POLL_ATTEMPT_COUNT,
        "the index worker to start the held lexical transaction",
        || {
            let records = stderr.snapshot();
            let (start, _) = records
                .match_indices("lexical commit committing")
                .nth(previous_commits)?;
            records[start..]
                .lines()
                .any(|line| {
                    line.contains("database=index")
                        && line.ends_with("SQLite worker beginning immediate transaction")
                })
                .then_some(())
        },
    )?;
    Ok(holder)
}

/// A server whose index write waits on a lock another process holds is stopped: the
/// write keeps its SQLite worker, so the worker's stop outlasts its bound; the close runs no
/// checkpoint. The stop still exits 0, ends the `SQLite worker shutdown` stage `timeout`
/// with the held worker named, and
/// retires `server.json` before the process leaves, while the held worker keeps the
/// election until the process exits.
#[test]
fn a_stop_whose_index_close_outlasts_its_bound_ends_timeout_and_retires_the_document() -> TestResult
{
    let directory = workspace()?;
    let root = directory.path();
    let configuration = fs::read_to_string(root.join("rift.toml"))?;
    fs::write(
        root.join("rift.toml"),
        format!("{configuration}[search]\ntimeouts.database = \"{HELD_INDEX_BUSY_TIMEOUT}\"\n"),
    )?;
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let mut child = rift_command()?
        .args(["server", "start", "--foreground"])
        .current_dir(root)
        .envs(SERVER_LOG_VARIABLES)
        .env(
            "RUST_LOG",
            format!("{STARTUP_TRACE_FILTER},rift_index::database_thread=debug"),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = StderrWatch::spawn(&mut child, FOREGROUND_LABEL)?;
    wait_for_foreground_server(root, &mut child, &stderr)?;
    wait_for(
        START_POLL_ATTEMPT_COUNT,
        "the initial lexical and trigram commits",
        || {
            let records = stderr.snapshot();
            let (_, after_commit) = records.split_once("lexical commit settled")?;
            after_commit
                .lines()
                .any(|line| {
                    line.contains("the trigram index took a batch of file rows")
                        && line.contains("pending=0")
                })
                .then_some(())
        },
    )?;

    let holder = hold_index_write(root, &stderr)?;
    stop_foreground_server(root, &mut child, &stderr)?;
    let status = wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the stopped server to exit",
        || exited(&mut child),
    )?;
    holder.execute_batch("ROLLBACK")?;
    let stderr = stderr.finished()?;
    assert!(
        status.success(),
        "the stop exits cleanly: {status:?}; {stderr}"
    );
    let worker_stage = stderr
        .lines()
        .find(|line| {
            line.contains("stage=SQLite worker shutdown") && line.contains("stop stage ended")
        })
        .ok_or_else(|| format!("the SQLite worker stage ended with a record: {stderr}"))?;
    assert!(worker_stage.contains("outcome=timeout"), "{worker_stage}");
    assert!(
        stderr.contains("SQLite worker outlasted the shutdown deadline")
            && stderr.contains("database closed; the write-ahead log stays for the next open"),
        "the held worker and the close without a checkpoint are named: {stderr}"
    );
    // The held writer still waits inside SQLite's busy handler when the process leaves:
    // a thread blocked in user space does not hold the exit, and the exit is the stop's
    // last record.
    let exit = stderr
        .lines()
        .rfind(|line| line.contains("process exits"))
        .ok_or_else(|| format!("the exit is recorded: {stderr}"))?;
    assert!(exit.contains("status=0"), "{exit}");
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("stage=tracing shutdown") && line.contains("outcome=ok")),
        "the tracing shutdown ends inside its bound: {stderr}"
    );
    // The held worker keeps its clone of the election guard, so the election is
    // released by the process exit, not by the stop.
    assert!(
        stderr.contains("a database thread still holds the workspace election"),
        "the stop names the held election: {stderr}"
    );
    assert!(
        !document_path(root).exists(),
        "a stop that ends timeout retires server.json; server.json: {:?}; stderr: {stderr}",
        fs::read_to_string(document_path(root))
    );
    failure_window.passed();
    Ok(())
}

// Native startup regression: https://github.com/volarized/rift/issues/447
#[test]
fn stop_after_large_fixture_rewrite_ends_the_process() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    write_large_fixture(root)?;
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let mut child = rift_command()?
        .args(["server", "start", "--foreground"])
        .current_dir(root)
        .envs(SERVER_LOG_VARIABLES)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = StderrWatch::spawn(&mut child, FOREGROUND_LABEL)?;
    let serving = wait_for_foreground_server(root, &mut child, &stderr)?;
    assert_eq!(serving.pid, child.id(), "the child itself must serve");

    // A published document identifies the listener. Changed source bytes then feed
    // invalidations during preparation or a later rebuild. Injected supervisor tests
    // separately prove cancellation while a capture remains held.
    write_large_fixture_with_value(root, 1)?;
    stop_foreground_server(root, &mut child, &stderr)?;

    // The stop helper already observes CLI completion and process exit within five seconds.
    let status = wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the stopped server's process to exit after the source rewrite",
        || exited(&mut child),
    )?;
    assert!(
        status.success(),
        "a stopped foreground server exits cleanly: {status:?}"
    );
    child.wait()?;
    let stderr = stderr.finished()?;
    assert!(
        stderr.contains("MCP server stopped"),
        "serving ended before the process left: {stderr}"
    );
    assert!(
        !document_path(root).exists(),
        "a graceful stop retires server.json; server.json: {}",
        document_text(root)
    );
    failure_window.passed();
    Ok(())
}

// Native startup regression: https://github.com/volarized/rift/issues/447
#[test]
fn stop_after_large_fixture_rewrite_ends_the_process_as_the_document_goes() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    write_large_fixture(root)?;
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let mut child = rift_command()?
        .args(["server", "start", "--foreground"])
        .current_dir(root)
        .env("RUST_LOG", STARTUP_TRACE_FILTER)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = StderrWatch::spawn(&mut child, FOREGROUND_LABEL)?;
    let serving = wait_for_foreground_server(root, &mut child, &stderr)?;
    assert_eq!(serving.pid, child.id(), "the child itself must serve");

    // Every rewrite changes bytes. The watcher owes validation during preparation or
    // a later rebuild; the document alone does not identify a capture or transaction.
    write_large_fixture_with_value(root, 1)?;
    let stop_started = std::time::Instant::now();
    let stopped = rift(root, &["server", "stop"])?;
    require_success(&stopped, "stop after the source rewrite")?;

    // Each poll reads the document before the process, so a poll never manufactures the
    // order it measures.
    let mut observations = Vec::with_capacity(GONE_POLL_ATTEMPT_COUNT as usize);
    let status = wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the stopped server's process to exit after the source rewrite",
        || {
            let document_present = document_path(root).exists();
            let exit = exited(&mut child);
            observations.push((document_present, exit.is_some()));
            exit
        },
    )?;
    assert!(
        status.success(),
        "a stopped foreground server exits cleanly: {status:?}; stderr: {}",
        stderr.after_exit()
    );
    assert!(
        stop_started.elapsed() <= DATABASE_REOPEN_STOP_BOUND,
        "stop and observed process exit must fit {DATABASE_REOPEN_STOP_BOUND:?}"
    );
    let lingering_polls = observations
        .iter()
        .filter(|&&(document_present, exited)| !document_present && !exited)
        .count();
    let lingering = POLL_INTERVAL * u32::try_from(lingering_polls).unwrap_or(u32::MAX);
    assert!(
        lingering <= DOCUMENT_GONE_GRACE,
        "the process leaves within {DOCUMENT_GONE_GRACE:?} of server.json going, observed \
         {lingering:?}; (document present, process exited) per poll: {observations:?}"
    );
    child.wait()?;
    let stderr = stderr.finished()?;
    assert!(
        stderr.contains("MCP server stopped"),
        "serving ended before the process left: {stderr}"
    );
    assert!(
        !document_path(root).exists(),
        "a graceful stop retires server.json; server.json: {}",
        document_text(root)
    );
    failure_window.passed();
    Ok(())
}

// Native startup regression: https://github.com/volarized/rift/issues/447
#[test]
fn a_stop_reports_success_only_once_the_election_it_waited_on_released() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    write_large_fixture(root)?;
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let mut child = rift_command()?
        .args(["server", "start", "--foreground"])
        .current_dir(root)
        .env("RUST_LOG", STARTUP_TRACE_FILTER)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = StderrWatch::spawn(&mut child, FOREGROUND_LABEL)?;
    let serving = wait_for_foreground_server(root, &mut child, &stderr)?;
    assert_eq!(serving.pid, child.id(), "the child itself must serve");

    // Search and stop run concurrently. Search may answer during preparation, so this
    // case observes election release without requiring a held search request.
    let searching = std::thread::spawn(move || {
        let _answer = search_request(serving.port, &serving.token, "beacon");
    });
    let stop_started = std::time::Instant::now();
    let stopping = std::thread::spawn({
        let root = root.to_owned();
        move || rift(&root, &["server", "stop"]).map_err(|error| error.to_string())
    });

    // Every stop asked while the first one waits meets the workspace mid-shutdown.
    // Each answer is read with the election state it was printed under. Only the
    // stop the server answers is required to report success: a sibling's request can
    // be cut by the cancellation the answered one triggered, and that stop refuses
    // with `server_stop_failed` rather than claiming a stop it never delivered.
    let mut observations = Vec::new();
    while !stopping.is_finished() {
        let again = rift(root, &["server", "stop"])?;
        observations.push((reports_stopped(&again), probe(root).election_held()));
    }
    let stopped = stopping
        .join()
        .map_err(|_| "the stop thread must not panic")??;
    observations.push((reports_stopped(&stopped), probe(root).election_held()));
    assert!(
        observations
            .iter()
            .any(|&(reported_stopped, _)| reported_stopped),
        "the stop the server answered must report success; observed (reported \
         stopped, election held) per stop: {observations:?}"
    );
    assert!(
        observations
            .iter()
            .all(|&(reported_stopped, election_held)| !reported_stopped || !election_held),
        "a stop reports success only once the election released; observed (reported \
         stopped, election held) per stop: {observations:?}"
    );

    // The election releases immediately before the process leaves, so a reported stop
    // is followed by the exit itself. The exit status is left unasserted: it carries
    // whether the drain finished inside the stop's budget, which this fixture's search
    // does not pin.
    wait_for(
        GONE_POLL_ATTEMPT_COUNT,
        "the stopped server's process to exit after its stop reported success",
        || exited(&mut child),
    )?;
    child.wait()?;
    assert!(
        stop_started.elapsed() <= DATABASE_REOPEN_STOP_BOUND,
        "stop and observed process exit must fit {DATABASE_REOPEN_STOP_BOUND:?}"
    );
    let stderr = stderr.finished()?;
    assert!(
        stderr.contains("MCP server stopped"),
        "serving ended before the process left: {stderr}"
    );
    assert!(
        !document_path(root).exists(),
        "a graceful stop retires server.json; server.json: {}",
        document_text(root)
    );
    let _ = searching.join();
    failure_window.passed();
    Ok(())
}

#[test]
fn concurrent_starts_agree_on_one_elected_server() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let mut children = Vec::with_capacity(CONCURRENT_START_COUNT);
    for _ in 0..CONCURRENT_START_COUNT {
        children.push(
            rift_command()?
                .args(["server", "start"])
                .current_dir(root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?,
        );
    }
    let mut facts = Vec::with_capacity(CONCURRENT_START_COUNT);
    for child in children {
        let output = child.wait_with_output()?;
        require_success(&output, "concurrent start")?;
        facts.push(listening_facts(&stdout_of(&output))?);
    }
    let (port, pid) = facts[0];
    assert!(
        facts.iter().all(|&observed| observed == (port, pid)),
        "every start must name the same server: {facts:?}"
    );

    let document: ServerLock = serde_json::from_slice(&fs::read(document_path(root))?)?;
    assert_eq!((document.port, document.pid), (port, pid));
    let serving = serving_document(root).ok_or("the elected server must be live")?;
    assert_eq!(serving, document);

    let stopped = rift(root, &["server", "stop"])?;
    require_success(&stopped, "stop after the race")?;
    assert!(!document_path(root).exists());
    assert!(serving_document(root).is_none());
    failure_window.passed();
    Ok(())
}

/// `rift index sync --full` beside a serving server hands the sync to that server and
/// follows it to its end: each stage line prints as the server passes it, the command
/// succeeds with the server's counts, and the same server keeps serving.
#[test]
fn an_index_sync_beside_a_server_runs_in_that_server() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let started = rift(root, &["server", "start"])?;
    require_success(&started, "the server's start")?;
    let (_, pid) = listening_facts(&stdout_of(&started))?;

    let synced = rift(root, &["index", "sync", "--full"])?;

    let stderr = String::from_utf8_lossy(&synced.stderr);
    assert!(
        synced.status.success(),
        "the serving server runs the sync: {}",
        harness::bounded_tail(&stderr)
    );
    let stages = ["source  indexed", "docs    indexed", "history analyzed"];
    for stage in stages {
        assert!(
            stderr.lines().any(|line| line.contains(stage)),
            "the command prints the {stage:?} line as the server passes it: {}",
            harness::bounded_tail(&stderr)
        );
    }
    // The success glyph is `✅` on a terminal that draws emoji and `[ok]` on one that
    // does not, such as a Windows console; the outcome line is the same after it.
    let stdout = stdout_of(&synced);
    assert!(
        stdout
            .lines()
            .next()
            .is_some_and(|line| line.contains(" Indexed ")),
        "the command ends with the server's outcome: {stdout}"
    );
    let followed = rift(root, &["index", "sync", "--initial", "--json"])?;
    require_success(&followed, "the second served sync")?;
    let document: serde_json::Value = serde_json::from_str(&stdout_of(&followed))?;
    assert_eq!(document["outcome"], "synced", "{document}");
    assert!(
        document["symbols"].as_u64().unwrap_or_default() >= 1,
        "the outcome carries the server's counts: {document}"
    );
    let background = rift(root, &["index", "sync", "--initial", "--background"])?;
    require_success(&background, "the background served sync")?;
    let hint = stdout_of(&background);
    assert!(
        hint.contains(&format!("(pid {pid})")) && hint.contains("rift server logs --level warn"),
        "a background sync names the server that runs it and the log its errors land in: {hint}"
    );
    let serving = serving_document(root).ok_or("the server keeps serving")?;
    assert_eq!(serving.pid, pid);
    failure_window.passed();
    Ok(())
}

/// `rift index compact` beside a serving server hands the compaction to that server: the
/// command succeeds where it used to refuse the held election, prints its start line and
/// the server's steps, reads keep answering while it runs, and the same server serves on.
#[test]
fn an_index_compact_beside_a_server_runs_in_that_server() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let started = rift(root, &["server", "start"])?;
    require_success(&started, "the server's start")?;
    let (_, pid) = listening_facts(&stdout_of(&started))?;
    let synced = rift(root, &["index", "sync"])?;
    require_success(&synced, "the served sync before the compaction")?;

    let compacting = std::thread::scope(|scope| {
        let compact =
            scope.spawn(|| rift(root, &["index", "compact"]).map_err(|error| error.to_string()));
        let read = rift(root, &["index", "info", "--json"]);
        (compact.join(), read)
    });
    let (compacted, read) = compacting;
    let compacted = compacted.map_err(|_| "the compaction thread panicked")??;
    require_success(&read?, "a read while the server compacts")?;
    let stderr = String::from_utf8_lossy(&compacted.stderr);
    assert!(
        compacted.status.success(),
        "the serving server runs the compaction: {}",
        harness::bounded_tail(&stderr)
    );
    assert!(
        stderr.contains("Compacting the index")
            && stderr.contains("folding the write-ahead log into the index")
            && stderr.contains("2 of 2 tables"),
        "the command prints its start line and the server's steps: {}",
        harness::bounded_tail(&stderr)
    );
    let json = rift(root, &["index", "compact", "--json"])?;
    require_success(&json, "the second served compaction")?;
    let document: serde_json::Value = serde_json::from_str(&stdout_of(&json))?;
    assert_eq!(document["outcome"], "compacted", "{document}");
    let serving = serving_document(root).ok_or("the server keeps serving")?;
    assert_eq!(serving.pid, pid);
    failure_window.passed();
    Ok(())
}

/// A sync handed to a serving server prints the warnings that server collected after its
/// stage lines, one group per kind, with no raw log record, and `--json` carries them.
#[test]
fn a_served_index_sync_prints_the_servers_warnings_below_its_stage_lines() -> TestResult {
    let directory = workspace_with_tables(
        &format!("{PROBES_DISABLED}\n[search.text]\nmax_chunk = \"1kb\"\n\n"),
        &format!("port = {}\n", assigned_port()?),
    )?;
    let root = directory.path();
    for number in 0..7 {
        fs::write(root.join(format!("blob{number}.rs")), b"x\0\0\n")?;
    }
    fs::write(root.join("GUIDE.md"), "Lights the beacon.\n".repeat(300))?;
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let started = rift(root, &["server", "start"])?;
    require_success(&started, "the server's start")?;

    let synced = rift(root, &["index", "sync"])?;
    let stderr = String::from_utf8_lossy(&synced.stderr);
    assert!(
        synced.status.success(),
        "{}",
        harness::bounded_tail(&stderr)
    );
    assert!(
        !stderr.contains("WARN"),
        "{}",
        harness::bounded_tail(&stderr)
    );
    let lines: Vec<&str> = stderr.lines().collect();
    let history = lines
        .iter()
        .position(|line| line.contains("history analyzed"))
        .ok_or("the history stage line prints")?;
    let left_out = lines
        .iter()
        .position(|line| line.contains("7 files left out of the index"))
        .ok_or("the left-out group prints")?;
    let chunked = lines
        .iter()
        .position(|line| line.contains("1 file past search.text.max_chunk"))
        .ok_or("the chunked group prints")?;
    assert!(history < left_out && left_out < chunked, "{stderr}");
    assert!(
        lines[left_out + 1..chunked]
            .iter()
            .any(|line| line.contains("and 2 more"))
    );

    let followed = rift(root, &["index", "sync", "--json"])?;
    require_success(&followed, "the served sync with --json")?;
    let document: serde_json::Value = serde_json::from_str(&stdout_of(&followed))?;
    assert_eq!(document["warnings"][0]["kind"], "left_out", "{document}");
    assert_eq!(
        document["warnings"][1]["paths"][0], "GUIDE.md",
        "{document}"
    );
    failure_window.passed();
    Ok(())
}

/// A refused election names its outcome and the holder's process once `server.json`
/// publishes it: a foreground start beside a published server leaves with
/// `server_already_serving`, and its refusal names the holder's pid and address.
/// Replays the refused election of the tracing plan's failure list.
#[test]
fn a_refused_foreground_start_names_the_published_holder() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    let started = rift(root, &["server", "start"])?;
    require_success(&started, "the published server's start")?;
    let (port, pid) = listening_facts(&stdout_of(&started))?;

    let refused = rift(root, &["server", "start", "--foreground"])?;

    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success(),
        "the published server holds the election: {}",
        harness::bounded_tail(&stderr)
    );
    for named in [
        "server_already_serving".to_owned(),
        format!("listening 127.0.0.1:{port}"),
        format!("pid {pid}"),
    ] {
        assert!(
            stderr.contains(&named),
            "the refusal names {named:?}: {}",
            harness::bounded_tail(&stderr)
        );
    }
    let serving = serving_document(root).ok_or("the published server keeps serving")?;
    assert_eq!(serving.pid, pid);
    failure_window.passed();
    Ok(())
}

/// Prints the failure window of every compiled-binary test whose process ended before its
/// own window printed - a nextest timeout or another kill - and fails when it printed one.
///
/// Run it after the nextest run, alone, so it prints no window of a test still running:
/// `cargo nextest run -p rift --test it --run-ignored only --no-tests fail -E
/// 'test(=server_cli::failure_windows_of_ended_tests)'`.
/// An attempt id in the form nextest documents: run id, binary id, stress index, test name.
const FIXTURE_ATTEMPT: &str =
    "55459fda-13fe-406a-b4e3-0230fd52bb03:rift::server_cli@stress-3$a_case";

/// The window files of [`FIXTURE_ATTEMPT`] in the `default` profile below `reports`.
fn fixture_window_files(reports: &Path) -> harness::WindowFiles {
    harness::WindowFiles::new(
        reports.join("default").join("failure-windows"),
        FIXTURE_ATTEMPT,
    )
}

/// A window that fails in its test's own process keeps its start and appends `ended_at`,
/// writes what it printed beside it, and prints each phase the test reached and each
/// registered process's label, the exit the test observed or that it observed none, and the
/// tail of its stderr copy.
#[test]
fn a_failing_window_keeps_its_files_and_prints_each_registered_process() -> TestResult {
    let reports = tempfile::tempdir()?;
    let files = fixture_window_files(reports.path());
    let window = harness::FailureWindow::begin_in(Some(files.clone()), Some(FIXTURE_ATTEMPT), &[]);
    files.register_process(4242, FOREGROUND_LABEL)?;
    files.register_process(4343, "rift mcp")?;
    let relay = harness::RelayedStderr::spawn(
        &b"MCP server stopping\nMCP server stopped\n"[..],
        files.stderr_copy(4242)?,
    );
    let relayed = tokio::runtime::Builder::new_current_thread()
        .build()?
        .block_on(relay.text())?;
    assert_eq!(relayed, "MCP server stopping\nMCP server stopped\n");
    let status = std::process::ExitStatus::default();
    files.record_exit(4242, status)?;
    files.record_exit(4242, status)?;
    files.record_exit(5555, status)?;
    files.record_phase("proxies stopped")?;

    drop(window);

    let start = harness::WindowStart::read(&files.start())?;
    assert!(start.ended_at.is_some(), "{start:?}");
    let [phase] = start.phases.as_slice() else {
        return Err(format!("one phase: {start:?}").into());
    };
    assert!(phase.ends_with(" proxies stopped"), "{phase}");
    assert_eq!(start.attempt.as_deref(), Some(FIXTURE_ATTEMPT));
    assert_eq!(
        start.processes,
        [
            harness::RegisteredProcess {
                pid: 4242,
                label: FOREGROUND_LABEL.to_owned(),
                exit: Some(format!("{status:?}")),
            },
            harness::RegisteredProcess {
                pid: 4343,
                label: "rift mcp".to_owned(),
                exit: None,
            },
        ]
    );
    let text = fs::read_to_string(files.text())?;
    for expected in [
        format!("\nphase: {phase}\n"),
        format!("---- process 4242: {FOREGROUND_LABEL} ----\nexit: {status:?}\n"),
        format!(
            "---- {} ----\nMCP server stopping\nMCP server stopped\n",
            files.stderr(4242).display()
        ),
        "---- process 4343: rift mcp ----\nexit: still running at the window".to_owned(),
        format!(
            "---- {} ----\nabsent: the harness drained no stderr",
            files.stderr(4343).display()
        ),
    ] {
        assert!(text.contains(&expected), "{expected:?} in {text}");
    }
    assert!(
        harness::killed_window_starts(reports.path())?.is_empty(),
        "a window carrying ended_at is left to the reader of its files"
    );
    let ended_at = start.ended_at.ok_or("the start carries ended_at")?;
    for expected in [
        format!("\nT: {ended_at}\n"),
        format!(
            "\nmachine: logical_cpus={} memory_bytes=not read by the harness system={} \
             architecture={}\n",
            std::thread::available_parallelism()?,
            std::env::consts::OS,
            std::env::consts::ARCH
        ),
    ] {
        assert!(text.contains(&expected), "{expected:?} in {text}");
    }
    if let Ok(name) = std::env::var("NEXTEST_TEST_NAME") {
        assert!(
            text.contains(&format!("NEXTEST_TEST_NAME={name}")),
            "the heading names the test: {text}"
        );
    }
    Ok(())
}

/// A stderr copy past its bound keeps the bytes before it, says where it cut, and ends
/// with the count of bytes it read and dropped; the window prints that count.
#[test]
fn a_cut_stderr_copy_counts_the_bytes_it_dropped() -> TestResult {
    let reports = tempfile::tempdir()?;
    let files = fixture_window_files(reports.path());
    let window = harness::FailureWindow::begin_in(Some(files.clone()), Some(FIXTURE_ATTEMPT), &[]);
    files.register_process(4242, FOREGROUND_LABEL)?;
    let mut copy = files
        .stderr_copy(4242)?
        .ok_or("a window with a start keeps a stderr copy")?;
    let bound = usize::try_from(harness::STDERR_FILE_BYTES_MAX)?;
    copy.write(&vec![b'a'; bound - 1]);
    copy.write(b"bcd");
    copy.write(b"efgh");
    drop(copy);

    drop(window);

    let kept = fs::read(files.stderr(4242))?;
    assert_eq!(kept[bound - 1], b'b', "the bytes before the bound are kept");
    let text = fs::read_to_string(files.text())?;
    for expected in [
        format!("[the copy reached its {bound}-byte bound; the rest is read and dropped]\n"),
        format!("[6 bytes past the {bound}-byte bound were read and dropped]\n"),
    ] {
        assert!(text.contains(&expected), "{expected:?} in the window");
    }
    Ok(())
}

/// A copy within its bound states no cut and no dropped bytes.
#[test]
fn a_stderr_copy_within_its_bound_states_no_drop() -> TestResult {
    let reports = tempfile::tempdir()?;
    let files = fixture_window_files(reports.path());
    let window = harness::FailureWindow::begin_in(Some(files.clone()), Some(FIXTURE_ATTEMPT), &[]);
    files.register_process(4242, FOREGROUND_LABEL)?;
    let mut copy = files
        .stderr_copy(4242)?
        .ok_or("a window with a start keeps a stderr copy")?;
    copy.write(b"MCP server ready\n");
    drop(copy);

    drop(window);

    let text = fs::read_to_string(files.text())?;
    assert!(text.contains("MCP server ready\n"), "{text}");
    assert!(!text.contains("read and dropped"), "{text}");
    Ok(())
}

/// Timestamped lines of the sources interleave by timestamp; a line without one stays
/// after the line before it; lines ahead of a source's first timestamp come first; one
/// timestamp keeps the order of the sources; blank lines are left out.
#[test]
fn merged_lines_interleave_by_timestamp() {
    let records = "[the first 9 bytes are cut by the 65536-byte bound]\n\
                   2026-10-05 10:00:00.100Z INFO a\n\n\
                   2026-10-05 10:00:00.300Z INFO c\n";
    let proxy = "2026-10-05 10:00:00.200Z INFO b\n  continued\n\
                 2026-10-05 10:00:00.300Z INFO d\n";
    assert_eq!(
        harness::merged_by_timestamp(&[("", records), ("rift mcp 7 | ", proxy)]),
        "[the first 9 bytes are cut by the 65536-byte bound]\n\
         2026-10-05 10:00:00.100Z INFO a\n\
         rift mcp 7 | 2026-10-05 10:00:00.200Z INFO b\n\
         rift mcp 7 |   continued\n\
         2026-10-05 10:00:00.300Z INFO c\n\
         rift mcp 7 | 2026-10-05 10:00:00.300Z INFO d\n"
    );
    assert_eq!(harness::merged_by_timestamp(&[("", ""), ("p ", "\n")]), "");
    assert_eq!(harness::printed_timestamp("2026-10-05 10:00:00.1Z x"), None);
    assert_eq!(harness::printed_timestamp("short"), None);
}

/// A window covering one workspace merges each registered `rift mcp` child's stderr into
/// that workspace's records by timestamp and says so under the process; a stderr file
/// holding the store's refusal is printed after the line saying the window falls back to
/// it.
#[test]
fn a_one_workspace_window_merges_proxy_stderr_and_falls_back_on_a_store_refusal() -> TestResult {
    let reports = tempfile::tempdir()?;
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let files = fixture_window_files(reports.path());
    let window =
        harness::FailureWindow::begin_in(Some(files.clone()), Some(FIXTURE_ATTEMPT), &[root]);
    files.register_process(4343, "rift mcp")?;
    files
        .stderr_copy(4343)?
        .ok_or("a window with a start keeps a stderr copy")?
        .write(b"2026-10-05 10:00:00.200Z INFO proxy line\n");
    let refusal = "rift: the log store refused a batch of 3; the log drain keeps it and \
                   retries every 250 ms: database is locked\n";
    let stderr_file = rift_mcp::stderr_file_path(root)?;
    fs::create_dir_all(
        stderr_file
            .parent()
            .ok_or("the stderr file has a directory")?,
    )?;
    fs::write(&stderr_file, refusal)?;

    drop(window);

    let text = fs::read_to_string(files.text())?;
    for expected in [
        "[merged by timestamp with the stderr of each line opening with `rift mcp 4343 | `]\n"
            .to_owned(),
        "rift mcp 4343 | 2026-10-05 10:00:00.200Z INFO proxy line\n".to_owned(),
        "---- process 4343: rift mcp ----".to_owned(),
        "merged by timestamp into the workspace's records above, each line opening with \
         `rift mcp 4343 | `\n"
            .to_owned(),
        format!(
            "---- {} ----\n[the log store refused writes (`rift: the log store refused a \
             batch`): the window falls back to this stderr file for the records the store \
             lacks]\n{refusal}",
            stderr_file.display()
        ),
    ] {
        assert!(text.contains(&expected), "{expected:?} in {text}");
    }
    Ok(())
}

/// A window that closes passed removes its start, its text, and every stderr copy.
#[test]
fn a_passing_window_removes_every_file_it_wrote() -> TestResult {
    let reports = tempfile::tempdir()?;
    let files = fixture_window_files(reports.path());
    let window = harness::FailureWindow::begin_in(Some(files.clone()), Some(FIXTURE_ATTEMPT), &[]);
    files.register_process(4242, FOREGROUND_LABEL)?;
    files
        .stderr_copy(4242)?
        .ok_or("a window with a start keeps a stderr copy")?
        .write(b"MCP server ready\n");
    files.record_exit(4242, std::process::ExitStatus::default())?;
    assert!(files.stderr(4242).exists());

    window.passed();

    let left: Vec<PathBuf> = fs::read_dir(reports.path().join("default").join("failure-windows"))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()?;
    assert!(left.is_empty(), "{left:?}");
    Ok(())
}

/// A start file reads back every key; a start without `ended_at` is a killed test's,
/// and a line the contract does not name is refused.
#[test]
fn a_start_file_reads_back_every_key() -> TestResult {
    let reports = tempfile::tempdir()?;
    let files = fixture_window_files(reports.path());
    fs::create_dir_all(files.start().parent().ok_or("the start has a directory")?)?;
    let start = format!(
        "test=a_case NEXTEST_ATTEMPT_ID={FIXTURE_ATTEMPT}\nattempt={FIXTURE_ATTEMPT}\n\
         started_at=2026-10-05T10:00:00Z\nroot=/tmp/fixture\n\
         process=4242 {FOREGROUND_LABEL}\nexit=4242 ExitStatus(unix_wait_status(0))\n"
    );
    fs::write(files.start(), &start)?;

    let read = harness::WindowStart::read(&files.start())?;
    assert_eq!(
        read.test,
        format!("a_case NEXTEST_ATTEMPT_ID={FIXTURE_ATTEMPT}")
    );
    assert_eq!(read.attempt.as_deref(), Some(FIXTURE_ATTEMPT));
    assert_eq!(
        read.started_at,
        "2026-10-05T10:00:00Z".parse::<jiff::Timestamp>()?
    );
    assert_eq!(read.roots, [PathBuf::from("/tmp/fixture")]);
    assert_eq!(
        read.processes,
        [harness::RegisteredProcess {
            pid: 4242,
            label: FOREGROUND_LABEL.to_owned(),
            exit: Some("ExitStatus(unix_wait_status(0))".to_owned()),
        }]
    );
    assert_eq!(read.ended_at, None);
    assert_eq!(
        harness::killed_window_starts(reports.path())?,
        [files.start()]
    );

    fs::write(
        files.start(),
        format!("{start}ended_at=2026-10-05T10:00:01Z\n"),
    )?;
    let ended = harness::WindowStart::read(&files.start())?;
    assert_eq!(ended.ended_at, Some("2026-10-05T10:00:01Z".parse()?));
    assert!(harness::killed_window_starts(reports.path())?.is_empty());

    for refused in [
        "exit=5555 ExitStatus(unix_wait_status(0))\n",
        "stage=stopping\n",
    ] {
        fs::write(files.start(), format!("{start}{refused}"))?;
        assert!(
            harness::WindowStart::read(&files.start()).is_err(),
            "{refused:?} is refused"
        );
    }
    Ok(())
}

/// The variable carries the test case name verbatim when it holds no character the SDK's
/// parse splits or trims at, writes those as `%XX`, and keeps inherited entries ahead.
#[test]
fn the_test_case_name_attribute_encodes_what_the_sdk_parse_splits_at() {
    assert_eq!(
        test_case::resource_attributes(None, FIXTURE_ATTEMPT),
        format!("test.case.name={FIXTURE_ATTEMPT}")
    );
    assert_eq!(
        test_case::resource_attributes(Some("service.namespace=ci"), "a, b%c\n"),
        "service.namespace=ci,test.case.name=a%2C%20b%25c%0A"
    );
    assert_eq!(
        test_case::resource_attributes(Some(" "), "a"),
        "test.case.name=a"
    );
}

#[test]
#[ignore = "run after a nextest run, to print the windows of the tests it ended"]
fn failure_windows_of_ended_tests() -> TestResult {
    let printed = harness::print_ended_windows()?;
    if printed > 0 {
        return Err(format!(
            "{printed} tests ended before their failure window printed; the windows are above"
        )
        .into());
    }
    Ok(())
}

#[test]
fn stale_document_is_replaced_by_a_fresh_election() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    fs::create_dir_all(root.join(".rift"))?;
    let stale = ServerLock {
        port: 12_345,
        token: "a".repeat(SERVER_TOKEN_LENGTH),
        pid: 1,
        identity: stale_identity(),
        server: rift_protocol::configuration::ServerConfiguration::default(),
        root: None,
        namespace: None,
    };
    fs::write(document_path(root), serde_json::to_vec(&stale)?)?;
    assert!(
        serving_document(root).is_none(),
        "a document without an election holder is not serving"
    );

    let started = rift(root, &["server", "start"])?;
    require_success(&started, "start over a stale document")?;
    let (_, pid) = listening_facts(&stdout_of(&started))?;
    assert_ne!(pid, 1, "a fresh server replaces the stale document");
    let document: ServerLock = serde_json::from_slice(&fs::read(document_path(root))?)?;
    assert_eq!(document.pid, pid);

    let stopped = rift(root, &["server", "stop"])?;
    require_success(&stopped, "stop after the stale replacement")?;
    assert!(!document_path(root).exists());
    failure_window.passed();
    Ok(())
}

#[test]
fn restart_replaces_the_serving_process() -> TestResult {
    let directory = workspace_on_the_default_range()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let started = rift(root, &["server", "start"])?;
    require_success(&started, "start before restart")?;
    let (_, first_pid) = listening_facts(&stdout_of(&started))?;

    // The restart's stop half polls until the first server released its
    // exclusive election lock, which the process holds for its whole life:
    // reaching the new listening line proves the old process stopped
    // serving. The new server may re-elect the same port, so port identity
    // is deliberately unasserted.
    let restarted = rift(root, &["server", "restart"])?;
    require_success(&restarted, "restart")?;
    let restarted_stdout = stdout_of(&restarted);
    assert!(
        restarted_stdout.contains("rift server listening on 127.0.0.1:"),
        "{restarted_stdout:?}"
    );
    let (_, second_pid) = listening_facts(&restarted_stdout)?;
    assert_ne!(second_pid, first_pid, "restart must elect a fresh process");
    let serving = serving_document(root).ok_or("the restarted server must be live")?;
    assert_eq!(serving.pid, second_pid);

    let stopped = rift(root, &["server", "stop"])?;
    require_success(&stopped, "stop after restart")?;
    assert!(serving_document(root).is_none());
    failure_window.passed();
    Ok(())
}

#[test]
fn stop_without_a_server_reports_and_discards_stale_state() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();

    let idle = rift(root, &["server", "stop"])?;
    require_success(&idle, "stop without any lock state")?;
    assert!(
        stdout_of(&idle).contains(&not_running_line(root)),
        "{:?}",
        stdout_of(&idle)
    );

    fs::create_dir_all(root.join(".rift"))?;
    fs::write(document_path(root), b"not json")?;
    let stale = rift(root, &["server", "stop"])?;
    require_success(&stale, "stop over a stale document")?;
    assert!(
        stdout_of(&stale).contains(&not_running_line(root)),
        "{:?}",
        stdout_of(&stale)
    );
    assert!(
        !document_path(root).exists(),
        "a stale document is discarded best effort"
    );
    Ok(())
}

/// A server that fails at startup exits before it listens: the start reports the failure the
/// server wrote to its stderr file, here the port another process holds.
#[test]
fn start_reports_a_server_that_exits_before_publishing() -> TestResult {
    let held = held_port_in_range()?;
    let directory = workspace_with_server_keys(&format!("port = {}\n", held.local_addr()?.port()))?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let started = rift(root, &["server", "start"])?;
    let stderr = String::from_utf8_lossy(&started.stderr);
    assert!(
        !started.status.success(),
        "a server that exits before publishing fails the start: {:?}",
        stdout_of(&started)
    );
    assert!(stderr.contains("server_start_failed"), "{stderr:?}");
    let port = held.local_addr()?.port();
    assert!(
        stderr.contains(&format!(
            "exited before it was listening: port {port} on 127.0.0.1 is in use"
        )),
        "{stderr:?}"
    );
    assert!(
        !document_path(root).exists(),
        "the failed server published nothing"
    );
    let recorded = fs::read_to_string(stderr_file_path(root)?)?;
    assert!(
        recorded.contains("failed to start"),
        "the stderr file carries the server's refusal: {recorded:?}"
    );
    failure_window.passed();
    Ok(())
}

#[test]
fn background_start_keeps_listening_and_reads_report_source_file_limit() -> TestResult {
    const SOURCE_FILES_MAX: usize = 1_000;
    let directory =
        workspace_with_server_keys(&format!("\n[source]\nfiles = {SOURCE_FILES_MAX}\n"))?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    for index in 0..SOURCE_FILES_MAX {
        fs::write(root.join(format!("unit_{index:04}.rs")), "")?;
    }

    let started = rift(root, &["server", "start"])?;
    require_success(&started, "start before background file discovery")?;
    let lock = serving_document(root).ok_or("the listener publishes before file discovery")?;

    let deadline = std::time::Instant::now() + START_WAIT_MAX;
    let mut refusal = None;
    while std::time::Instant::now() < deadline {
        let answer = symbol_request(lock.port, &lock.token, "beacon", "lib.rs")?;
        let body = answer
            .split_once("\r\n\r\n")
            .ok_or("the MCP response must contain an HTTP body")?
            .1;
        let response: serde_json::Value = serde_json::from_str(body)?;
        let result = &response["result"];
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        if result["isError"] == true && text.starts_with("error - limit exceeded\n") {
            refusal = Some((result.clone(), text.to_owned()));
            break;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
    let (result, text) = refusal.ok_or("background discovery must report the files limit")?;
    assert!(result.get("structuredContent").is_none(), "{result}");
    assert_eq!(
        result["content"].as_array().map(Vec::len),
        Some(1),
        "{result}"
    );
    assert!(!text.contains("phase"), "{text}");
    assert!(
        text.lines().any(|line| line
            == format!(
                "limit source.files: {} over {SOURCE_FILES_MAX}",
                SOURCE_FILES_MAX + 1
            )),
        "{text}"
    );
    failure_window.passed();
    Ok(())
}

/// The zero-byte file under `.rift` a server claims the election on, by
/// locking it exclusively.
const ELECTION_FILE_NAME: &str = "server.lock";

/// Polls while waiting for a spawned server's stderr refusal.
const RECORD_READ_ATTEMPT_COUNT: u32 = 50;

fn debug_lingering_lock(stage: &str, path: &Path) {
    rift_tracing::debug!(
        component = "mcp",
        stage,
        pid = std::process::id(),
        path = %path.display(),
        "lingering shared lock test"
    );
}

/// A claim that meets any lock on the election file loses the start election,
/// a shared one included. This test keeps a shared lock on the file the way a
/// probe's lock outlives the probe on Windows, which releases a closed handle's
/// locks lazily, so the first server `rift server start` spawns loses an
/// election no process holds and exits. Once the lock goes, the start spawns
/// again inside its window and reports the server it elected.
// Leaked handles: https://github.com/volarized/rift/issues/484
#[test]
fn a_start_lost_to_a_lingering_shared_lock_spawns_again() -> TestResult {
    let directory = workspace_on_the_default_range()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);
    fs::create_dir_all(root.join(".rift"))?;
    let lingering = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(".rift").join(ELECTION_FILE_NAME))?;
    lingering.try_lock_shared()?;
    let election_path = root.join(".rift").join(ELECTION_FILE_NAME);
    debug_lingering_lock("acquired", &election_path);

    // The start writes into files: on Windows the detached server inherits the
    // starting process's handles, so a pipe would stay open until it leaves.
    let output = tempfile::tempdir()?;
    let stdout_path = output.path().join("start.stdout");
    let stderr_path = output.path().join("start.stderr");
    let mut start = rift_command()?
        .args(["server", "start"])
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(fs::File::create(&stdout_path)?)
        .stderr(fs::File::create(&stderr_path)?)
        .spawn()?;
    let lost = wait_for(
        RECORD_READ_ATTEMPT_COUNT,
        "the lost election's stderr refusal",
        || {
            fs::read_to_string(stderr_file_path(root).ok()?)
                .ok()
                .filter(|printed| printed.contains("server_already_serving"))
        },
    );
    for name in ["index", "metrics"] {
        assert!(
            !root.join(".rift").join(name).exists(),
            "a refused child opens no database: {name}"
        );
    }
    debug_lingering_lock("unlock requested", &election_path);
    let unlocked = lingering.unlock();
    debug_lingering_lock(
        if unlocked.is_ok() {
            "unlock returned ok"
        } else {
            "unlock returned error"
        },
        &election_path,
    );
    unlocked?;
    debug_lingering_lock("handle drop requested", &election_path);
    drop(lingering);
    debug_lingering_lock("handle dropped", &election_path);
    let status = start.wait()?;
    lost?;

    let stdout = fs::read_to_string(&stdout_path)?;
    let stderr = fs::read_to_string(&stderr_path)?;
    assert!(
        status.success(),
        "the start must serve once the lock goes: status {status:?}, stdout {stdout:?}, \
         stderr {stderr:?}"
    );
    let (_, pid) = listening_facts(&stdout)?;
    let serving = serving_document(root).ok_or("the started server must be live")?;
    assert_eq!(serving.pid, pid);
    failure_window.passed();
    Ok(())
}

#[test]
fn status_reports_absent_stale_and_serving_states() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let absent = rift(root, &["server", "status"])?;
    require_success(&absent, "status without any lock state")?;
    assert!(
        stdout_of(&absent).contains(&not_running_line(root)),
        "{:?}",
        stdout_of(&absent)
    );

    fs::create_dir_all(root.join(".rift"))?;
    let stale = ServerLock {
        port: 12_345,
        token: "a".repeat(SERVER_TOKEN_LENGTH),
        pid: 1,
        identity: stale_identity(),
        server: rift_protocol::configuration::ServerConfiguration::default(),
        root: None,
        namespace: None,
    };
    fs::write(document_path(root), serde_json::to_vec(&stale)?)?;
    let stale_status = rift(root, &["server", "status"])?;
    require_success(&stale_status, "status over a stale document")?;
    let stale_stdout = stdout_of(&stale_status);
    assert!(
        stale_stdout.contains("found a stale .rift/server.json"),
        "{stale_stdout:?}"
    );
    assert!(
        stale_stdout.contains("no process holds the election lock"),
        "{stale_stdout:?}"
    );
    assert!(
        document_path(root).exists(),
        "status never discards the stale document"
    );

    let started = rift(root, &["server", "start"])?;
    require_success(&started, "start before the serving status")?;
    let (port, pid) = listening_facts(&stdout_of(&started))?;
    let document: ServerLock = serde_json::from_slice(&fs::read(document_path(root))?)?;
    let serving_status = rift(root, &["server", "status"])?;
    require_success(&serving_status, "status while serving")?;
    let serving_stdout = stdout_of(&serving_status);
    assert!(
        serving_stdout.contains(&format!(
            "rift server listening on 127.0.0.1:{port} (pid {pid}, v{version})",
            version = document.identity.version
        )),
        "{serving_stdout:?}"
    );
    let printed = rift(root, &["--version"])?;
    require_success(&printed, "version")?;
    assert_eq!(
        stdout_of(&printed).trim(),
        concat!("rift ", env!("CARGO_PKG_VERSION")),
        "rift --version prints the package version alone"
    );

    let stopped = rift(root, &["server", "stop"])?;
    require_success(&stopped, "stop after the serving status")?;
    failure_window.passed();
    Ok(())
}

#[test]
fn a_variable_overrides_rift_toml_in_the_started_server() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    // A declaration answers under the address its package gives it.
    fs::write(root.join("Cargo.toml"), harness::RUST_PROJECT_MANIFEST)?;
    fs::write(root.join("lib.rs"), deep_source())?;
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let variables = [("RIFT_PROVIDERS_SYNTAX_MAX_DEPTH", "2048")];
    require_success(
        &rift_with_variables(root, &["server", "start"], &variables)?,
        "start with variables",
    )?;
    let serving = serving_document(root).ok_or("probe must report the started server")?;
    let declared =
        serde_json::to_value(query::tool_params(&query::declaration("deep", "lib.rs"))?)?;
    // A debug build takes seconds to answer from a file nested this deep, so only a server
    // that hangs reaches the limit of one request.
    let answer_max = POLL_INTERVAL.saturating_mul(START_POLL_ATTEMPT_COUNT);
    // The text of a file past the bound answers too; its declaration only once it is parsed.
    wait_for(
        START_POLL_ATTEMPT_COUNT,
        "the declaration of the deep file",
        || {
            tool_request_with_timeout(
                serving.port,
                &serving.token,
                "search",
                &declared,
                Some(answer_max),
            )
            .ok()
            .filter(|answer| answer.contains("pub fn deep() -> i32"))
        },
    )?;

    require_success(&rift(root, &["server", "stop"])?, "stop")?;
    failure_window.passed();
    Ok(())
}

#[test]
fn a_misspelled_variable_refuses_every_request_naming_it() -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    let _cleanup = StopOnDrop::new(root);
    let failure_window = harness::FailureWindow::begin(root);

    let answer = started_answer_holding(
        root,
        &[("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENT", "5000000")],
        "beacon",
        "configuration_invalid",
    )?;
    assert!(
        answer.contains("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENT"),
        "{answer}"
    );
    assert!(
        answer.contains("RIFT_PROVIDERS_SYNTAX_MAX_SYNTAX_ELEMENTS"),
        "{answer}"
    );

    require_success(&rift(root, &["server", "stop"])?, "stop")?;
    failure_window.passed();
    Ok(())
}

/// The line a status or stop prints when no server runs in the workspace folder `root`.
fn not_running_line(root: &Path) -> String {
    let folder = root.file_name().expect("a workspace folder has a name");
    format!(
        "Rift server is not currently running in {}.",
        folder.to_string_lossy()
    )
}
