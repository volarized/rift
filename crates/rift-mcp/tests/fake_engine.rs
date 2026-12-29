//! Language engines scripted in `sh`, for the walks a real engine answers only in one
//! condition: a seed it prepares no call hierarchy item at, an engine that announces no
//! work, an answer naming bytes the served file does not hold.
//!
//! Each engine reads LSP frames from standard input and answers from the request's
//! method alone, so a suite proves how the server handles that answer without installing
//! a real engine. Every script serves Rust through `[languages.rust.lsp]`.

use serde_json::json;

use crate::workspace_client::{
    ServedWorkspace, TestResult, call_retrying_acceptance, served_workspace, tool_request,
};

/// The `sh` function `messages`, which writes each LSP message of standard input as one line
/// and ends after `exit`. One `perl` process reads every message of an engine, so a
/// message starts no process: a loaded machine starts one slowly enough that a `dd` per
/// message outlasts a 1 s `server.timeouts.index`. No byte is read past the current message, and
/// with an argument a message of 64 KiB or more is read that many seconds late, after the line
/// `late` on standard error.
///
/// `sh` reads a line byte by byte, so a large line can outlast a read on a loaded machine. A
/// message of 64 KiB or more is written as its first 4 KiB, which hold its method.
#[cfg(unix)]
const MESSAGES: &str = r#"messages() {
  exec perl -e '
    use strict;
    $| = 1;
    my $late = shift;
    sub line {
      my $line = "";
      while (sysread(STDIN, my $byte, 1)) {
        return $line if $byte eq "\n";
        $line .= $byte;
      }
      exit;
    }
    while (1) {
      my ($length) = line() =~ /([0-9]+)/;
      line();
      my $large = $length >= 65536;
      if ($late && $large) {
        print STDERR "late\n";
        sleep $late;
      }
      my $body = "";
      while (length($body) < $length) {
        sysread(STDIN, $body, $length - length($body), length($body)) or exit;
      }
      print $large ? substr($body, 0, 4096) : $body, "\n";
      exit if index($body, "\"method\":\"exit\"") >= 0;
    }
  ' -- "$@"
}
"#;

/// Answers `script` with the function `messages` defined before it.
#[cfg(unix)]
pub(crate) fn reading_messages(script: &str) -> String {
    format!("{MESSAGES}{script}")
}

/// A `sh` engine serving references and call hierarchy that begins and ends its work at
/// start, so the session reads it ready once quiet, and answers every request `null`: a
/// prepare that gives no item.
pub(crate) const READY_UNPREPARED_ENGINE: &str = r#"frame() { printf 'Content-Length: %d\r\n\r\n%s' "${#1}" "$1"; }
while IFS= read -r header; do
  IFS= read -r blank
  length=${header%?}; length=${length##*[!0-9]}
  body=$(dd bs=1 count="$length" 2>/dev/null)
  case "$body" in *'"id":'*) id=${body#*\"id\":}; id=${id%%[!0-9]*} ;; *) id= ;; esac
  case "$body" in
    *'"method":"initialize"'*)
      frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{\"referencesProvider\":true,\"callHierarchyProvider\":true}}}"
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"begin","title":"analysis"}}}'
      frame '{"jsonrpc":"2.0","method":"$/progress","params":{"token":"fake/analysis","value":{"kind":"end"}}}' ;;
    *'"id":'*) frame "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}" ;;
  esac
done
"#;

#[path = "fake_engine/script.rs"]
mod script;
pub(crate) use script::SCRIPTED_CALLS_ENGINE;
/// The `PROGRESS` step of an engine that announces no work, so the session reads it
/// unconfirmed.
pub(crate) const UNANNOUNCED_WORK: &str = ":";

/// The `lib.rs` a scripted calls engine answers about: `beacon` on line 0, and `caller` on
/// lines 2 to 4, calling it on line 3.
const SCRIPTED_CALLS_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[lib]\npath = \"lib.rs\"\n",
    ),
    (
        "lib.rs",
        "pub fn beacon() {}\n\npub fn caller() {\n    beacon();\n}\n",
    ),
];

/// The lines a scripted calls engine names: the callee's on an outgoing answer, and the
/// call's on an incoming one.
#[derive(Clone, Copy)]
pub(crate) struct ScriptedLines {
    pub(crate) callee: u32,
    pub(crate) caller: u32,
}

/// The lines `lib.rs` holds `beacon` and its call in.
pub(crate) const SERVED_LINES: ScriptedLines = ScriptedLines {
    callee: 0,
    caller: 3,
};

/// Writes `script` into a new directory, and answers that directory, which the caller
/// holds while the engine runs, with the `[languages.rust.lsp]` table running the script.
pub(crate) fn rust_engine(script: &str) -> TestResult<(tempfile::TempDir, String)> {
    let engine = tempfile::tempdir()?;
    let path = engine.path().join("engine.sh");
    std::fs::write(&path, script)?;
    let command = serde_json::to_string(&path)?;
    let table = format!("[languages.rust.lsp]\ncommand = [\"sh\", {command}]\n");
    Ok((engine, table))
}

/// Serves [`SCRIPTED_CALLS_FILES`] under a scripted calls engine that runs `progress` at
/// start and names `lines`, once the first publication answers a search.
pub(crate) async fn scripted_calls_workspace(
    progress: &str,
    lines: ScriptedLines,
) -> TestResult<(tempfile::TempDir, ServedWorkspace)> {
    let (engine, configuration) = rust_engine(
        &SCRIPTED_CALLS_ENGINE
            .replace("PROGRESS", progress)
            .replace("CALLEE_LINE", &lines.callee.to_string())
            .replace("CALLER_LINE", &lines.caller.to_string()),
    )?;
    let served = served_workspace(SCRIPTED_CALLS_FILES, Some(configuration)).await?;
    call_retrying_acceptance(
        &served.1,
        tool_request("search_retrieval", &json!({"query": "caller"})),
    )
    .await?;
    Ok((engine, served))
}
