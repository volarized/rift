//! Quoting of text for the POSIX shell commands Rift prints.

use std::borrow::Cow;

/// `text` as one POSIX shell word: unchanged when it holds only `[A-Za-z0-9._/-]` and does
/// not start with `-`, else between single quotes with each `'` written as `'\''`.
#[must_use]
pub fn shell_word(text: &str) -> Cow<'_, str> {
    let safe = !text.is_empty()
        && !text.starts_with('-')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-'));
    if safe {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(format!("'{}'", text.replace('\'', "'\\''")))
    }
}

#[cfg(test)]
mod tests {
    use super::shell_word;

    #[test]
    fn plain_words_stay_unquoted() {
        assert_eq!(shell_word("codex-1"), "codex-1");
        assert_eq!(shell_word("feat/a.b_c"), "feat/a.b_c");
        assert_eq!(shell_word("-rf"), "'-rf'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
        assert_eq!(shell_word(""), "''");
    }
}
