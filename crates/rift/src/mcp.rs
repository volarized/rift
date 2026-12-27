//! Values of the `rift mcp` command line and its `rift mcp hook` subcommand.
//!
//! `rift mcp hook` is the Claude Code `PreToolUse` hook `rift configure mcp --agent=claude`
//! installs: it reads the hook input on stdin and, for a Rift call that needs a worktree and
//! names none from a working folder in a linked worktree, prints the call's arguments with
//! that folder as their worktree, in `context` or in each side of a `change`.

use std::io::{self, Read, Write};
use std::path::Path;

use clap::Subcommand;
use rift_mcp::OutputPolicy;
use rift_protocol::context::Worktree;
use serde_json::{Value, json};

#[derive(Debug, Subcommand)]
pub(super) enum McpCommand {
    /// Fill a missing `context` of a Rift call from the Claude Code hook input on stdin.
    #[command(hide = true)]
    Hook,
}

/// The prefix of every tool name Claude Code gives a call to the `rift` MCP server.
const TOOL_PREFIX: &str = "mcp__rift__";

/// Answers one Claude Code `PreToolUse` hook call: reads its input from `input` and writes
/// the changed arguments to `output`, or nothing when the call stays as it is.
///
/// # Errors
///
/// Returns the I/O error of reading `input` or writing `output`. Input that is not the
/// JSON of a hook call leaves the call as it is.
pub(super) fn run_hook(mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    let mut text = String::new();
    input.read_to_string(&mut text)?;
    let Some(answer) = serde_json::from_str(&text)
        .ok()
        .and_then(|call| hook_answer(&call, in_linked_worktree))
    else {
        return Ok(());
    };
    writeln!(output, "{answer}")?;
    output.flush()
}

/// Whether `folder`, which the hook input names, lies in a linked worktree. `false` for a
/// folder that may not be resolved beside the folder this process runs in; see
/// [`rift_core::may_resolve`].
fn in_linked_worktree(folder: &Path) -> bool {
    let current = std::env::current_dir().ok();
    rift_core::may_resolve(folder, current.as_deref())
        && rift_mcp::repository::in_linked_worktree(folder)
}

/// The hook answer for the hook input `call`: every argument of a Rift call that reads code
/// and names no context, plus `context` naming the call's `cwd` as its worktree, when
/// `linked` says that folder lies in a linked worktree. `None` leaves the call as it is: a
/// call in the main worktree still meets the required-context refusal, so the agent names
/// its worktree rather than reading the main one by default.
///
/// Claude Code replaces the whole argument set with `updatedInput`, so the answer copies
/// every argument the call carried. A context that needs a worktree and names none, such as
/// `revision=HEAD`, takes the folder too, and so does each such side of a `change`. One that
/// names a project stays as it is.
fn hook_answer(call: &Value, linked: impl Fn(&Path) -> bool) -> Option<Value> {
    let tool = call.get("tool_name")?.as_str()?.strip_prefix(TOOL_PREFIX)?;
    let mut arguments = match call.get("tool_input") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(_) => return None,
    };
    let unnamed: Vec<_> = rift_mcp::schema::contexts_without_worktree(tool, Some(&arguments))
        .into_iter()
        .filter(|unnamed| unnamed.context.project().is_none())
        .collect();
    if unnamed.is_empty() {
        return None;
    }
    let cwd = call.get("cwd")?.as_str()?;
    if !Path::new(cwd).is_absolute() || !linked(Path::new(cwd)) {
        return None;
    }
    for unnamed in unnamed {
        let context = unnamed
            .context
            .with_worktree(Worktree::Path(cwd.to_owned()));
        arguments.insert(unnamed.argument.to_owned(), Value::String(context.value()));
    }
    Some(json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "updatedInput": arguments,
        }
    }))
}

/// Which representations of tool answers `rift mcp` forwards.
///
/// The variants carry no documentation of their own: clap renders a value's
/// doc comment as per-value help, which turns the whole command's help into
/// its long form.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum OutputMode {
    All,
    #[default]
    Text,
}

impl From<OutputMode> for OutputPolicy {
    fn from(mode: OutputMode) -> Self {
        match mode {
            OutputMode::All => Self::All,
            OutputMode::Text => Self::Text,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use clap::ValueEnum as _;
    use rift_history::fixture::{commit_all, git, init};
    use rift_mcp::OutputPolicy;
    use serde_json::{Value, json};

    use super::{OutputMode, hook_answer, run_hook};

    /// An absolute folder of a linked worktree, as the platform spells one.
    const LINKED: &str = if cfg!(windows) {
        r"C:\work\example-project\.claude\worktrees\agent-a"
    } else {
        "/work/example-project/.claude/worktrees/agent-a"
    };

    #[allow(
        clippy::needless_pass_by_value,
        reason = "call sites build the json inline"
    )]
    fn call(tool: &str, cwd: &str, input: Value) -> Value {
        json!({
            "hook_event_name": "PreToolUse",
            "cwd": cwd,
            "tool_name": tool,
            "tool_input": input,
        })
    }

    #[allow(
        clippy::needless_pass_by_value,
        reason = "call sites build the json inline"
    )]
    fn filled(arguments: Value) -> Value {
        json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "updatedInput": arguments}})
    }

    #[test]
    fn hook_fills_a_missing_context_from_cwd_and_keeps_every_argument() {
        let input = json!({"query": "load", "limit": 5});
        let answer = hook_answer(&call("mcp__rift__search", LINKED, input), |_| true);
        assert_eq!(
            answer,
            Some(filled(json!({
                "query": "load",
                "limit": 5,
                "context": format!("worktree={LINKED}"),
            })))
        );
        for empty in [
            json!({"query": "load", "context": ""}),
            json!({"query": "load", "context": null}),
        ] {
            let answer = hook_answer(&call("mcp__rift__search", LINKED, empty), |_| true);
            assert_eq!(
                answer,
                Some(filled(
                    json!({"query": "load", "context": format!("worktree={LINKED}")})
                ))
            );
        }
    }

    #[test]
    fn hook_leaves_a_context_that_needs_no_worktree_and_fills_the_others() {
        for context in ["worktree=agent-b", "revision=main", "project=docs-site"] {
            let input = json!({"query": "load", "context": context});
            assert_eq!(
                hook_answer(&call("mcp__rift__search", LINKED, input), |_| true),
                None,
                "{context}"
            );
        }
        for context in ["revision=HEAD~1", "package=pkg:cargo/serde@1.0.228"] {
            let input = json!({"query": "load", "context": context});
            assert_eq!(
                hook_answer(&call("mcp__rift__search", LINKED, input), |_| true),
                Some(filled(json!({
                    "query": "load",
                    "context": format!("worktree={LINKED}&{context}"),
                }))),
                "{context}"
            );
        }
    }

    /// Each side of a change that names no worktree gets the folder, and keeps its revision;
    /// a side that names a worktree or a project stays as it is.
    #[test]
    fn hook_names_the_worktree_of_each_side_of_a_change() {
        let folder = format!("worktree={LINKED}");
        for (input, expected) in [
            (
                json!({"page": 2}),
                json!({"page": 2, "from": folder, "to": folder}),
            ),
            (
                json!({"from": "revision=HEAD", "to": "worktree=agent-b"}),
                json!({"from": format!("{folder}&revision=HEAD"), "to": "worktree=agent-b"}),
            ),
        ] {
            assert_eq!(
                hook_answer(&call("mcp__rift__change", LINKED, input), |_| true),
                Some(filled(expected))
            );
        }
        for input in [
            json!({"from": "worktree=.", "to": "worktree=agent-b"}),
            json!({"from": "revision=main", "to": "worktree=agent-b"}),
            json!({"from": "project=docs-site&revision=HEAD"}),
        ] {
            assert_eq!(
                hook_answer(&call("mcp__rift__change", LINKED, input), |_| true),
                None
            );
        }
    }

    #[test]
    fn hook_ignores_other_tools() {
        for tool in [
            "Bash",
            "mcp__docs__search",
            "mcp__rift__feedback",
            "mcp__rift__",
        ] {
            assert_eq!(
                hook_answer(&call(tool, LINKED, json!({"query": "load"})), |_| true),
                None,
                "{tool}"
            );
        }
    }

    fn repository() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().expect("repository");
        init(directory.path());
        fs::write(directory.path().join("lib.rs"), "pub fn load() {}\n").expect("source");
        commit_all(directory.path(), "add source");
        let main = fs::canonicalize(directory.path()).expect("canonical main");
        (directory, main)
    }

    fn hook_output(cwd: &Path) -> String {
        let input = call(
            "mcp__rift__symbols",
            cwd.to_str().expect("temporary path is UTF-8"),
            json!({"symbol": "load"}),
        );
        let mut output = Vec::new();
        run_hook(input.to_string().as_bytes(), &mut output).expect("hook runs");
        String::from_utf8(output).expect("hook output is UTF-8")
    }

    #[test]
    fn hook_leaves_a_call_from_the_main_worktree_unchanged() {
        let (_directory, main) = repository();
        assert_eq!(hook_output(&main), "");
        assert_eq!(hook_output(&main.join(".claude")), "");
    }

    #[test]
    fn hook_fills_a_call_from_a_nested_linked_worktree() {
        let (_directory, main) = repository();
        let agent = main.join(".claude/worktrees/agent-a");
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                agent.to_str().expect("UTF-8"),
                "HEAD",
            ],
        );
        let answer: Value = serde_json::from_str(&hook_output(&agent)).expect("hook answers JSON");
        assert_eq!(
            answer,
            filled(json!({"symbol": "load", "context": format!("worktree={}", agent.display())}))
        );
    }

    #[test]
    fn hook_leaves_input_that_is_not_a_hook_call() {
        let mut output = Vec::new();
        run_hook(&b"not json"[..], &mut output).expect("hook runs");
        assert!(output.is_empty());
    }

    #[test]
    fn the_default_mode_is_text() {
        assert_eq!(OutputMode::default(), OutputMode::Text);
        assert_eq!(
            OutputPolicy::from(OutputMode::default()),
            OutputPolicy::Text
        );
    }

    #[test]
    fn each_mode_converts_to_its_policy() {
        assert_eq!(OutputPolicy::from(OutputMode::All), OutputPolicy::All);
        assert_eq!(OutputPolicy::from(OutputMode::Text), OutputPolicy::Text);
    }

    #[test]
    fn modes_are_spelled_all_and_text() {
        let names: Vec<_> = OutputMode::value_variants()
            .iter()
            .filter_map(OutputMode::to_possible_value)
            .map(|value| value.get_name().to_owned())
            .collect();
        assert_eq!(names, ["all", "text"]);
    }
}
