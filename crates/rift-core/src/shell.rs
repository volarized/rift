//! The words Rift prints inside a command line a person can run.

/// Whether `text` may stand in a printed command: it holds only `[A-Za-z0-9._/-]` and does
/// not start with `-`. No shell, POSIX or Windows, reads such a word as anything but one
/// argument; any other text gets no command line.
#[must_use]
pub fn is_command_word(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with('-')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::is_command_word;

    #[test]
    fn only_plain_words_may_enter_a_command() {
        for word in ["codex-1", "feat/a.b_c", "19", "/work/example-project"] {
            assert!(is_command_word(word), "{word}");
        }
        for word in [
            "", "-rf", "a b", "it's", "a;b", "$(id)", "a&b", "a|b", "a%b", "a\nb", "\"x\"", "a`b",
            "ä",
        ] {
            assert!(!is_command_word(word), "{word:?}");
        }
    }
}
