//! Finds the statements of a TOML text that has syntax errors, from the text alone.

/// One statement, or a line that no statement can be told from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Statement<'text> {
    /// The line that names a table, readable or not.
    Header(&'text str),
    /// A key with its value: all lines of a readable value, else the first line alone.
    Entry(&'text str),
    /// A line below the first one of a value that cannot be read: a part of that value, or a
    /// statement of its own.
    Below(&'text str),
}

/// The statements of `text` in order, without empty lines and comments. `None` when a string
/// over several lines is not closed, as any line can then be text, and with a conflict
/// marker of Git that belongs to no other one.
pub(super) fn statements(text: &str) -> Option<Vec<Statement<'_>>> {
    let mut lines = text.lines();
    let marks = ["<<<<<<<", "=======", ">>>>>>>"];
    if lines.any(|line| marks.iter().any(|mark| line.starts_with(mark))) {
        return None;
    }
    let mut found = Vec::new();
    // How much of the text is left where the last value that cannot be read ends.
    let mut left_after_value = usize::MAX;
    let mut rest = text;
    while !rest.is_empty() {
        let whole = rest;
        let (line, below) = whole.split_at(line_end(whole));
        rest = below;
        let written = line.trim();
        if written.is_empty() || written.starts_with('#') {
            continue;
        }
        if whole.len() > left_after_value {
            found.push(Statement::Below(line));
            continue;
        }
        if written.starts_with('[') || lacks_bracket(written) {
            found.push(Statement::Header(line));
            continue;
        }
        let (entry, after) = whole.split_at(value_end(whole)?);
        if entry.len() > line.len() && toml::from_str::<toml::Table>(entry).is_ok() {
            rest = after;
            found.push(Statement::Entry(entry));
        } else {
            left_after_value = after.len();
            found.push(Statement::Entry(line));
        }
    }
    Some(found)
}

/// The parts of the dotted key that `text` begins with, up to one that cannot be read, and what
/// follows them.
pub(super) fn leading_keys(text: &str) -> (Vec<String>, &str) {
    const SPACE: [char; 2] = [' ', '\t'];
    let mut keys = Vec::new();
    let mut rest = text.trim_start_matches(SPACE);
    while let Some((key, after)) = leading_key(rest) {
        keys.push(key);
        rest = after.trim_start_matches(SPACE);
        let Some(next) = rest.strip_prefix('.') else {
            break;
        };
        rest = next.trim_start_matches(SPACE);
    }
    (keys, rest)
}

/// One part of a key at the start of `text`, and what follows it.
fn leading_key(text: &str) -> Option<(String, &str)> {
    if text.starts_with(['"', '\'']) {
        let (string, after) = text.split_at(string_end(text, 0)?);
        // Parse just this key so escapes are interpreted even when its value is lost.
        let row: toml::Table = toml::from_str(&format!("{string} = 0")).ok()?;
        return Some((row.into_iter().next()?.0, after));
    }
    let (key, after) = text.split_at(bare_length(text));
    (!key.is_empty()).then(|| (key.to_owned(), after))
}

/// How many bytes at the start of `text` make up a bare word.
pub(super) fn bare_length(text: &str) -> usize {
    let is_bare = |letter: char| letter.is_ascii_alphanumeric() || "-_".contains(letter);
    text.find(|letter| !is_bare(letter)).unwrap_or(text.len())
}

/// Whether `line` begins a table and not an array inside a value: such an array holds no bare
/// word but these four.
pub(super) fn begins_table(line: &str) -> bool {
    let name = line.trim_start_matches(['[', ' ', '\t']);
    let word = &name[..bare_length(name)];
    line.starts_with('[')
        && word.starts_with(|letter: char| letter.is_ascii_alphabetic())
        && !["true", "false", "inf", "nan"].contains(&word)
}

/// Whether `line` names a table without the bracket that begins it.
fn lacks_bracket(line: &str) -> bool {
    let line = line.split('#').next().unwrap_or(line).trim_end();
    line.ends_with(']') && !line.contains(['[', '='])
}

/// Where the first line of `text` ends, with its line break.
fn line_end(text: &str) -> usize {
    text.find('\n').map_or(text.len(), |at| at + 1)
}

/// The end of the line on which the entry at the start of `text` closes all its brackets, or
/// where a table begins before that. `None` in a string over several lines that is not closed.
fn value_end(text: &str) -> Option<usize> {
    let mut open = 0_usize;
    let mut at = 0;
    while let Some(next) = text[at..].find(['"', '\'', '#', '[', ']', '{', '}', '\n']) {
        at += next;
        match text.as_bytes()[at] {
            b'\n' => {
                at += 1;
                let line = &text[at..at + line_end(&text[at..])];
                if open == 0 || begins_table(line.trim()) {
                    return Some(at);
                }
            }
            b'#' => at += text[at..].find('\n').unwrap_or(text.len() - at),
            b'[' | b'{' => {
                open += 1;
                at += 1;
            }
            b']' | b'}' => {
                open = open.saturating_sub(1);
                at += 1;
            }
            _ => at = string_end(text, at)?,
        }
    }
    Some(text.len())
}

/// Where the string that begins at `start` ends. One on a single line ends with that line at the
/// latest; `None` for one over several lines that is not closed.
fn string_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let quote = bytes[start];
    let quotes_at = |at: usize| {
        let quotes = bytes[at..].iter().take_while(|byte| **byte == quote);
        quotes.count()
    };
    let has_lines = quotes_at(start) >= 3;
    let mut at = start + if has_lines { 3 } else { 1 };
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if quote == b'"' => {
                let escaped = bytes.get(at + 1).is_some_and(|byte| *byte != b'\n');
                at += 1 + usize::from(escaped);
            }
            b'\n' if !has_lines => return Some(at),
            byte if byte == quote => {
                let quotes = quotes_at(at);
                match (has_lines, quotes) {
                    (false, _) => return Some(at + 1),
                    // Up to two quotes before the closing three belong to the text.
                    (true, 3..) => return Some(at + quotes.min(5)),
                    (true, _) => at += quotes,
                }
            }
            _ => at += 1,
        }
    }
    (!has_lines).then_some(at)
}

#[cfg(test)]
mod tests {
    use super::Statement::{Below, Entry, Header};
    use super::{Statement, leading_keys, statements};

    #[test]
    fn statements_are_told_apart_by_brackets_quotes_and_line_breaks() {
        let cases: &[(&str, &[Statement<'_>])] = &[
            (
                "[lib]\nname = 'a' # [b]\n\n# c = {\n",
                &[Header("[lib]\n"), Entry("name = 'a' # [b]\n")],
            ),
            // An array over several lines, with brackets in a comment and in a string.
            (
                "a = [ # ]\n '#]',\n]\nb = 1",
                &[Entry("a = [ # ]\n '#]',\n]\n"), Entry("b = 1")],
            ),
            // Brackets that never close.
            (
                "a = {\nb = 1\n[lib]\nc = 2\n",
                &[
                    Entry("a = {\n"),
                    Below("b = 1\n"),
                    Header("[lib]\n"),
                    Entry("c = 2\n"),
                ],
            ),
            (
                "a = [\n[1],\n[true],\n['x']\n[[bin]]\nb = 1\n",
                &[
                    Entry("a = [\n"),
                    Below("[1],\n"),
                    Below("[true],\n"),
                    Below("['x']\n"),
                    Header("[[bin]]\n"),
                    Entry("b = 1\n"),
                ],
            ),
            (
                "a = [\n[lib\nb = 1\n",
                &[Entry("a = [\n"), Header("[lib\n"), Entry("b = 1\n")],
            ),
            // Closed brackets around a value that cannot be read.
            (
                "a = [\n???\n]\nb = 1\n",
                &[
                    Entry("a = [\n"),
                    Below("???\n"),
                    Below("]\n"),
                    Entry("b = 1\n"),
                ],
            ),
            // A string on one line ends with it.
            (
                "a = \"x [\nb = 'y {\nc = \"\\\"]\"\n",
                &[
                    Entry("a = \"x [\n"),
                    Entry("b = 'y {\n"),
                    Entry("c = \"\\\"]\"\n"),
                ],
            ),
            // Text over several lines holds no statement.
            (
                "a = \"\"\"\n[lib]\n\"\"\"\"\nb = '''\nc = 1'''\n",
                &[
                    Entry("a = \"\"\"\n[lib]\n\"\"\"\"\n"),
                    Entry("b = '''\nc = 1'''\n"),
                ],
            ),
            (
                "[lib]\r\na = [\r\n 1,\r\n]\r\nb = 1\r\n",
                &[
                    Header("[lib]\r\n"),
                    Entry("a = [\r\n 1,\r\n]\r\n"),
                    Entry("b = 1\r\n"),
                ],
            ),
            (
                " [target.'cfg(any(a, b))'.dependencies]\n??\nlib] # [b]\n",
                &[
                    Header(" [target.'cfg(any(a, b))'.dependencies]\n"),
                    Entry("??\n"),
                    Header("lib] # [b]\n"),
                ],
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(statements(text).as_deref(), Some(*expected), "{text}");
        }
    }

    #[test]
    fn an_open_text_or_conflict_leaves_no_statement() {
        for text in [
            "[lib]\nname = 'a'\nb = \"\"\"\n[package]\n",
            "a = '''\n[lib]\n",
            "[lib]\n=======\n",
        ] {
            assert_eq!(statements(text), None, "{text}");
        }
    }

    #[test]
    fn a_line_begins_with_the_parts_of_its_key() {
        for (text, expected, rest) in [
            ("name = 'a'", &["name"][..], "= 'a'"),
            (" kit . path= 1", &["kit", "path"], "= 1"),
            ("\"a.b\".'c d'.e = 1", &["a.b", "c d", "e"], "= 1"),
            ("na me = 1", &["na"], "me = 1"),
            ("lib]", &["lib"], "]"),
            ("dependencies.", &["dependencies"], ""),
            ("a.'b", &["a"], "'b"),
            ("???", &[], "???"),
            ("'name = 1", &[], "'name = 1"),
        ] {
            let (keys, after) = leading_keys(text);
            assert_eq!(
                (keys, after),
                (expected.iter().map(ToString::to_string).collect(), rest)
            );
        }
    }
}
