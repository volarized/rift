//! The words Rift prints inside a command line a person can run, and the escape for text
//! a repository supplies.

use std::borrow::Cow;
use std::fmt::Write as _;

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

/// Whether a terminal or reader takes `character` as more than a letter: a control
/// character, or a format character that hides text or flips its direction.
fn is_hidden(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{ad}'
                | '\u{34f}'
                | '\u{600}'..='\u{605}'
                | '\u{61c}'
                | '\u{6dd}'
                | '\u{70f}'
                | '\u{890}'..='\u{891}'
                | '\u{8e2}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fffb}'
                | '\u{110bd}'
                | '\u{110cd}'
                | '\u{13430}'..='\u{1343f}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

/// `text` with each control and bidirectional formatting character written as an escape,
/// so one fact stays on one line and a name cannot reorder or hide what is printed around
/// it.
///
/// The escapes are `\n`, `\r`, `\t`, and `\u{HEX}`. Other characters, backslash and quote
/// included, stay as they are.
#[must_use]
pub fn visible(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_hidden) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other if is_hidden(other) => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(other));
            }
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::{index_sync_command, is_command_word, visible};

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
    fn escape_and_direction_characters_print_as_escapes() {
        assert_eq!(visible("a\u{1b}[31mb\u{202e}c"), "a\\u{1b}[31mb\\u{202e}c");
        assert_eq!(visible("a\nb"), "a\\nb");
        assert_eq!(visible("a\u{e0041}b\u{fe0f}c"), "a\\u{e0041}b\\u{fe0f}c");
        assert_eq!(visible("a\u{ad}\u{180e}b"), "a\\u{ad}\\u{180e}b");
        assert_eq!(visible("plain é"), "plain é");
        assert!(matches!(visible("x"), std::borrow::Cow::Borrowed(_)));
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
