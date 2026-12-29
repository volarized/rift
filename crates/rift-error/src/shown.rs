//! How a message shows text that a caller, a repository or the configuration supplies: on one
//! line, with every hidden character written as an escape.

use std::borrow::Cow;
use std::fmt::Write as _;

/// Most characters of a supplied text that [`excerpt`] shows, its escapes counted as written.
pub const EXCERPT_CHARACTERS_MAX: usize = 200;

/// Whether a terminal or reader takes `character` as more than a letter: a control
/// character, or a format character that hides text or flips its direction.
#[must_use]
pub fn is_hidden(character: char) -> bool {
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
        push_visible(&mut out, character);
    }
    Cow::Owned(out)
}

/// `text` as [`visible`] writes it, with its line breaks kept: for a text that a message shows
/// on several lines on purpose.
#[must_use]
pub fn visible_lines(text: &str) -> String {
    text.split('\n').map(visible).collect::<Vec<_>>().join("\n")
}

/// `text` with each line after its first indented by two spaces: a foreign text, such as the
/// excerpt of a file with a syntax error, whose lines then look like none that Rift writes.
#[must_use]
pub fn indented_lines(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join("\n  ")
}

/// The start of [`visible`] `text`, at most [`EXCERPT_CHARACTERS_MAX`] characters long and
/// followed by `...` when more follows. No escape is cut in two.
#[must_use]
pub fn excerpt(text: &str) -> String {
    let mut out = String::new();
    let mut shown = 0;
    for character in text.chars() {
        let end = out.len();
        push_visible(&mut out, character);
        shown += out[end..].chars().count();
        if shown > EXCERPT_CHARACTERS_MAX {
            out.truncate(end);
            out.push_str("...");
            break;
        }
    }
    out
}

fn push_visible(out: &mut String, character: char) {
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

#[cfg(test)]
mod tests {
    use super::{EXCERPT_CHARACTERS_MAX, excerpt, indented_lines, visible, visible_lines};

    #[test]
    fn hidden_characters_print_as_escapes_and_others_as_they_are() {
        for (text, shown) in [
            ("a\nb", "a\\nb"),
            ("a\rb", "a\\rb"),
            ("a\tb", "a\\tb"),
            ("a\u{1b}[31mb", "a\\u{1b}[31mb"),
            ("a\u{85}b", "a\\u{85}b"),
            ("a\u{ad}\u{180e}b", "a\\u{ad}\\u{180e}b"),
            ("a\u{200b}b", "a\\u{200b}b"),
            ("a\u{200e}b\u{200f}c", "a\\u{200e}b\\u{200f}c"),
            ("a\u{2028}b\u{2029}c", "a\\u{2028}b\\u{2029}c"),
            ("a\u{202a}b\u{202e}c", "a\\u{202a}b\\u{202e}c"),
            ("a\u{2066}b\u{2069}c", "a\\u{2066}b\\u{2069}c"),
            ("a\u{61c}b\u{feff}c", "a\\u{61c}b\\u{feff}c"),
            ("a\u{e0041}b\u{fe0f}c", "a\\u{e0041}b\\u{fe0f}c"),
            ("\"a\" 'b' `c` \\d", "\"a\" 'b' `c` \\d"),
            ("plain \u{e9}", "plain \u{e9}"),
            ("", ""),
        ] {
            assert_eq!(visible(text), shown);
            assert_eq!(excerpt(text), shown);
        }
        assert!(matches!(visible("x"), std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn a_text_of_several_lines_keeps_its_line_breaks_alone() {
        assert_eq!(visible_lines("a\tb\n  c\r\n\n"), "a\\tb\n  c\\r\n\n");
        assert_eq!(visible_lines(""), "");
    }

    #[test]
    fn each_line_after_the_first_is_indented() {
        assert_eq!(indented_lines("a"), "a");
        assert_eq!(indented_lines("a\r\n 1 | b\nc\n"), "a\n   1 | b\n  c");
    }

    #[test]
    fn an_excerpt_is_bounded_and_cuts_no_escape() {
        let whole = "a".repeat(EXCERPT_CHARACTERS_MAX);
        assert_eq!(excerpt(&whole), whole);
        assert_eq!(excerpt(&format!("{whole}b")), format!("{whole}..."));
        let almost = "a".repeat(EXCERPT_CHARACTERS_MAX - 1);
        assert_eq!(excerpt(&format!("{almost}\n")), format!("{almost}..."));
        let hidden = excerpt(&"\u{202e}".repeat(100_000));
        assert_eq!(hidden, format!("{}...", "\\u{202e}".repeat(25)));
    }
}
