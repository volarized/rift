//! The context an answer read, as its text and JSON name it.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::argument::ReadContext;

/// Label in front of the context line of an answer element.
pub const CONTEXT_LABEL: &str = "context";

/// What one answer read: the context value and the checkout behind it.
///
/// The text of an answer writes it as `context: <value>`, with ` (main worktree)` after a
/// value that names the main worktree. Passed back as `context`, the value reads the same
/// worktree or branch.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {"value":"worktree=.","worktree":"/work/example-project","branch":"main","head":"038ba410ffc77064f73241cbb1101cada0c8dd6f"},
    {"value":"worktree=agent-a&revision=main","worktree":"/work/example-project/.claude/worktrees/agent-a","ref":"refs/heads/main","commit":"5b0e1c7d4a92f3860c1de7745a0b9e2f61c8d304"},
]))]
pub struct AnswerContext {
    /// The context as a call takes it, with the worktree by `.` or its name.
    pub value: ReadContext,
    /// Folder of the worktree.
    pub worktree: String,
    /// Branch the worktree has checked out. Absent when detached or for a revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Commit `HEAD` of the worktree names. Absent for a revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Full reference name the revision names, such as `refs/heads/main`. Absent for a
    /// commit id or a parent such as `HEAD~1`.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Commit the revision names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// Writes the value as the context line names it: `worktree=.&revision=main (main worktree)`.
impl fmt::Display for AnswerContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.value.fmt(formatter)
    }
}
