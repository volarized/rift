//! Server stop routes must release the engine's live descendants.

use super::{
    FOREGROUND_LABEL, GONE_POLL_ATTEMPT_COUNT, SERVER_LOG_VARIABLES, START_POLL_ATTEMPT_COUNT,
    StderrWatch, StopOnDrop, TestResult, answer_body, exited, rift_command, stop_foreground_server,
    symbol_request, tool_request_with_timeout, wait_for, wait_for_foreground_server, workspace,
};
use crate::workspace_client::query;
use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const PROCESS_BOUND: Duration = Duration::from_secs(10);

struct Foreign(Child);

impl Drop for Foreign {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn connection(listener: &TcpListener) -> TestResult<(u8, TcpStream)> {
    let (mut stream, _) = wait_for(GONE_POLL_ATTEMPT_COUNT, "engine connection", || {
        listener.accept().ok()
    })?;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(PROCESS_BOUND))?;
    stream.set_write_timeout(Some(PROCESS_BOUND))?;
    let mut role = [0];
    stream.read_exact(&mut role)?;
    Ok((role[0], stream))
}

#[derive(Clone, Copy)]
enum Stop {
    Command,
    #[cfg(unix)]
    Signal,
    #[cfg(unix)]
    Hangup,
    Idle,
}

fn engine_tree_ends(stop: Stop) -> TestResult {
    let directory = workspace()?;
    let root = directory.path();
    fs::write(
        root.join("Cargo.toml"),
        crate::harness::RUST_PROJECT_MANIFEST,
    )?;
    let _cleanup = StopOnDrop::new(root);
    fs::write(
        root.join("engine.py"),
        include_str!("../../../rift-lsp/tests/fixtures/process_tree.py"),
    )?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?.to_string();
    let python = if cfg!(windows) { "python" } else { "python3" };
    let mut foreign = Foreign(
        Command::new(python)
            .arg(root.join("engine.py"))
            .args(["foreign", &address])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let (name, mut foreign_stream) = connection(&listener)?;
    assert_eq!(name, b'f');
    let mut byte = [0];
    foreign_stream.read_exact(&mut byte)?;
    assert_eq!(byte, [b'h']);
    let mut configuration = fs::read_to_string(root.join("rift.toml"))?;
    if matches!(stop, Stop::Idle) {
        configuration = configuration.replace("timeouts.idle = \"60s\"", "timeouts.idle = \"2s\"");
    }
    std::fmt::Write::write_fmt(
        &mut configuration,
        format_args!(
            "\n[languages.rust]\nlsp = 'fixture'\n[lsp.fixture]\n\
         command = ['{python}', 'engine.py', 'leader', '{address}', 'normal']\n\
         settle_delay = '10ms'\n"
        ),
    )?;
    fs::write(root.join("rift.toml"), configuration)?;
    let mut server = rift_command()?
        .args(["server", "start", "--foreground"])
        .envs(SERVER_LOG_VARIABLES)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stderr = StderrWatch::spawn(&mut server, FOREGROUND_LABEL)?;
    let serving = wait_for_foreground_server(root, &mut server, &stderr)?;
    let symbol = wait_for(START_POLL_ATTEMPT_COUNT, "captured declaration", || {
        let answer = symbol_request(serving.port, &serving.token, "beacon", "lib.rs").ok()?;
        let body = answer_body(&answer).ok()?;
        let rows = query::rows(&body["result"]["structuredContent"]).ok()?;
        rows.first()
            .and_then(|row| query::iri(row, "symbol").ok())
            .map(str::to_owned)
    })?;
    let answer = tool_request_with_timeout(
        serving.port,
        &serving.token,
        "edges",
        &serde_json::json!({"symbol": symbol}),
        Some(PROCESS_BOUND),
    )?;
    let result = answer_body(&answer)?;
    assert_ne!(result["result"]["isError"], true, "{result}");
    let (first_name, first) = connection(&listener)?;
    let (second_name, second) = connection(&listener)?;
    let (mut descendant, _leader) = match (first_name, second_name) {
        (b'd', b'l') => (first, second),
        (b'l', b'd') => (second, first),
        names => return Err(format!("unexpected engine connections: {names:?}").into()),
    };
    descendant.read_exact(&mut byte)?;
    assert_eq!(byte, [b'h']);
    match stop {
        Stop::Command => stop_foreground_server(root, &mut server, &stderr)?,
        #[cfg(unix)]
        Stop::Signal | Stop::Hangup => {
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(i32::try_from(server.id())?),
                if matches!(stop, Stop::Hangup) {
                    nix::sys::signal::Signal::SIGHUP
                } else {
                    nix::sys::signal::Signal::SIGTERM
                },
            )?;
        }
        Stop::Idle => {}
    }
    let status = wait_for(GONE_POLL_ATTEMPT_COUNT, "server exit", || {
        exited(&mut server)
    })?;
    assert!(status.success(), "{status:?}: {}", stderr.after_exit());
    prove_descendant_end(&mut descendant, &mut foreign_stream, &mut foreign)
}

fn prove_descendant_end(
    descendant: &mut TcpStream,
    foreign_stream: &mut TcpStream,
    foreign: &mut Foreign,
) -> TestResult {
    let mut byte = [0];
    // The closed connection is the death gate. Windows reports a killed process as a
    // reset connection. No heartbeat observation is inferred from elapsed time.
    let end = descendant.read(&mut byte);
    let failure = end.as_ref().err().map(std::io::Error::kind);
    let reset = cfg!(windows) && failure == Some(ErrorKind::ConnectionReset);
    assert!(
        reset || matches!(end, Ok(0)),
        "descendant must exit with server: {end:?}"
    );
    foreign_stream.write_all(b"p")?;
    foreign_stream.read_exact(&mut byte)?;
    assert_eq!(byte, [b'h']);
    assert!(foreign.0.try_wait()?.is_none());
    Ok(())
}

#[test]
fn stop_command_ends_engine_descendants() -> TestResult {
    engine_tree_ends(Stop::Command)
}

#[cfg(unix)]
#[test]
fn sigterm_ends_engine_descendants() -> TestResult {
    engine_tree_ends(Stop::Signal)
}

#[test]
fn idle_stop_ends_engine_descendants() -> TestResult {
    engine_tree_ends(Stop::Idle)
}

#[cfg(unix)]
#[test]
fn sighup_ends_engine_descendants() -> TestResult {
    engine_tree_ends(Stop::Hangup)
}
