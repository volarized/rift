//! The words Rift prints inside a command line a person can run.

/// Whether `text` may stand in a printed command: it holds only `[A-Za-z0-9._/:-]` and does
/// not start with `-` or `:`; `:` is plain in POSIX shells, cmd.exe and PowerShell. No shell,
/// POSIX or Windows, reads such a word as anything but one argument; any other text gets no
/// command line.
#[must_use]
pub fn is_command_word(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with(['-', ':'])
        && text.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-' | b':')
        })
}

/// The `rift index sync` command line that indexes the worktree called `name`, or `None`
/// when the name is not a command word. The `--worktree=` form keeps a name that starts
/// with `-` from reading as an option.
#[must_use]
pub fn index_sync_command(name: &str) -> Option<String> {
    is_command_word(name).then(|| format!("rift index sync --worktree={name}"))
}

#[cfg(test)]
mod tests {
    use super::{index_sync_command, is_command_word};

    #[test]
    fn a_worktree_name_gets_a_command_only_as_a_command_word() {
        for name in ["a;touch x", "-rf", "$(id)", "a b", "a\nb", ""] {
            assert_eq!(index_sync_command(name), None, "{name:?}");
        }
        assert_eq!(
            index_sync_command("codex-1").as_deref(),
            Some("rift index sync --worktree=codex-1")
        );
    }

    #[test]
    fn only_plain_words_may_enter_a_command() {
        for word in [
            "codex-1",
            "feat/a.b_c",
            "19",
            "/work/example-project",
            "typescript:tsx",
            "C:/work/example-project",
        ] {
            assert!(is_command_word(word), "{word}");
        }
        for word in [
            "", "-rf", ":tsx", "a b", "it's", "a;b", "$(id)", "a&b", "a|b", "a%b", "a\nb", "\"x\"",
            "a`b", "ä",
        ] {
            assert!(!is_command_word(word), "{word:?}");
        }
    }
}
