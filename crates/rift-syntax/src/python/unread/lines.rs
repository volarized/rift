//! Lines of a Python source, their columns and the names they can bind.

use std::ops::Range;

use tree_sitter::Node;

use crate::PythonKeyword;

/// White space before the first word of a line.
const INDENT: [char; 4] = [' ', '\t', '\u{c}', '\r'];
const BYTE_ORDER_MARK: char = '\u{feff}';
/// Signs between the names of an assignment target.
const TARGET_SIGNS: [char; 8] = [',', '.', '*', '(', ')', '[', ']', ':'];

/// The text of one line without the white space around it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Line<'source> {
    pub(crate) start: usize,
    /// `None` when other text stands before this one on the line.
    pub(crate) column: Option<usize>,
    text: &'source str,
}

impl<'source> Line<'source> {
    /// The names, keywords and stars of the line.
    fn words(self) -> impl Iterator<Item = (Range<usize>, &'source str)> {
        let mut at = 0;
        std::iter::from_fn(move || {
            let rest = self.text.get(at..)?;
            let word = &rest[rest.find(|c: char| c == '*' || begins_name(c))?..];
            let end = if word.starts_with('*') {
                1
            } else {
                word.find(|c: char| !unicode_ident::is_xid_continue(c))
                    .unwrap_or(word.len())
            };
            let start = self.text.len() - word.len();
            at = start + end;
            Some((self.start + start..self.start + at, &word[..end]))
        })
    }

    pub(crate) fn keyword(self) -> Option<PythonKeyword> {
        self.words()
            .next()
            .and_then(|(_, word)| PythonKeyword::parse(word))
    }

    /// The name that a `def` or `class` line declares; empty when none is written.
    pub(crate) fn header(self) -> Option<Range<usize>> {
        let mut words = self.words();
        let (mut at, mut word) = words.next()?;
        if PythonKeyword::Async.matches(word) {
            (at, word) = words.next()?;
        }
        if !PythonKeyword::Def.matches(word) && !PythonKeyword::Class.matches(word) {
            return None;
        }
        Some(words.next().map_or(at.end..at.end, |(name, _)| name))
    }

    /// Whether every name of the line can be bound by the statement it begins.
    fn binds_names(self) -> bool {
        matches!(
            self.keyword(),
            Some(
                PythonKeyword::Import
                    | PythonKeyword::From
                    | PythonKeyword::Global
                    | PythonKeyword::For
                    | PythonKeyword::With
            )
        )
    }

    /// The part of the line before the `=` of an assignment.
    fn targets(self) -> Option<Self> {
        let (text, value) = self.text.split_at(self.text.find('=')?);
        let is_target = |c: char| {
            c.is_whitespace() || TARGET_SIGNS.contains(&c) || unicode_ident::is_xid_continue(c)
        };
        (!value.starts_with("==") && text.chars().all(is_target)).then_some(Self { text, ..self })
    }

    fn begins_with_name(&self) -> bool {
        self.text.starts_with(begins_name)
    }
}

fn begins_name(c: char) -> bool {
    c == '_' || unicode_ident::is_xid_start(c)
}

/// The lines of `range` that hold text.
pub(crate) fn lines(source: &str, range: Range<usize>) -> impl Iterator<Item = Line<'_>> {
    let mut next = range.start;
    let first = range.start;
    let text = source.get(range).unwrap_or_default();
    text.split_inclusive('\n').filter_map(move |line| {
        let at = next;
        next += line.len();
        let text = line.trim_start_matches(INDENT);
        let indent = line.len() - text.len();
        let text = text.trim_end();
        let start = at + indent;
        let column = if at == first {
            blank_column(source, start)
        } else {
            Some(indent)
        };
        (!text.is_empty()).then_some(Line {
            start,
            column,
            text,
        })
    })
}

/// The column of `at` when only white space is before it on its line. Reads that space alone,
/// so many places on one long line do not read the line again.
fn blank_column(source: &str, at: usize) -> Option<usize> {
    let above = source.get(..at)?.trim_end_matches(INDENT);
    let begins = above.ends_with('\n') || above.trim_start_matches(BYTE_ORDER_MARK).is_empty();
    begins.then_some(at - above.len())
}

/// The column of an element that begins its line.
pub(super) fn element_column(source: &str, element: Node<'_>) -> Option<usize> {
    blank_column(source, element.start_byte())
}

/// The width of the white space before the first text on the line of `element`.
pub(crate) fn element_indentation(source: &str, element: Node<'_>) -> usize {
    let line = element.start_byte() - element.start_position().column;
    let text = source.get(line..).unwrap_or_default();
    text.len() - text.trim_start_matches(INDENT).len()
}

/// The least column at which a line of `range` begins with a name or a keyword.
pub(super) fn least_column(source: &str, range: Range<usize>) -> Option<usize> {
    lines(source, range)
        .filter(Line::begins_with_name)
        .filter_map(|line| line.column)
        .min()
}

/// The first line of `range` that begins with a name or a keyword at `column` or before it.
pub(crate) fn dedent(source: &str, range: Range<usize>, column: usize) -> Option<usize> {
    lines(source, range)
        .find(|line| line.column.is_some_and(|own| own <= column) && line.begins_with_name())
        .map(|line| line.start)
}

/// The end of the line that `range` stops in; its own end when that line has none of its text.
pub(super) fn last_line_end(source: &str, range: &Range<usize>) -> usize {
    let text = source.get(range.clone()).unwrap_or_default();
    if text.trim_end_matches(INDENT).ends_with('\n') {
        return range.end;
    }
    let rest = source.get(range.end..).unwrap_or_default();
    range.end + rest.find('\n').unwrap_or(rest.len())
}

pub(super) fn has_text(source: &str, range: &Range<usize>) -> bool {
    source
        .get(range.clone())
        .is_some_and(|text| !text.trim().is_empty())
}

/// What holds the text whose names are read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Held {
    /// Unread code. Each name in it can be bound there.
    Code,
    /// A string. Only lines written like a statement that binds names count.
    String,
}

/// What the lines below the last one that decided so are to it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Below {
    /// The suite of a definition, which binds names of its own.
    Suite,
    /// More of the same statement.
    Statement,
}

/// The names that a text can bind in the scope its outermost lines stand in.
#[derive(Debug, Default)]
pub(crate) struct Written {
    pub(crate) names: Vec<Range<usize>>,
    /// Whether the text has a star import.
    pub(crate) star: bool,
    /// Up to where each later name of the last line is among the names.
    pub(crate) read: usize,
}

impl Written {
    fn add(&mut self, line: Line<'_>) {
        let mut imports = false;
        for (at, word) in line.words() {
            if PythonKeyword::Star.matches(word) {
                self.star |= imports;
            } else {
                self.names.push(at);
            }
            imports = PythonKeyword::Import.matches(word);
        }
    }
}

/// The names that `range` can bind. An empty range stands for the line it is on.
pub(crate) fn written_names(source: &str, range: &Range<usize>, held: Held) -> Written {
    let end = match held {
        Held::Code => last_line_end(source, range),
        Held::String => range.end,
    };
    let mut written = Written::default();
    let mut above: Option<(usize, Below)> = None;
    for line in lines(source, range.start..end) {
        written.read = range.start;
        let below = above
            .filter(|(column, _)| line.column.is_some_and(|own| own > *column))
            .map(|(_, below)| below);
        if below == Some(Below::Suite) {
            continue;
        }
        let may_declare = held == Held::Code || below.is_none();
        if may_declare
            && let Some(column) = line.column
            && let Some(name) = line.header()
        {
            if !name.is_empty() {
                written.names.push(name);
            }
            above = Some((column, Below::Suite));
            continue;
        }
        let whole = held == Held::Code || line.binds_names();
        if below.is_none()
            && let Some(column) = line.column
        {
            above = whole.then_some((column, Below::Statement));
        }
        if whole || below.is_some() {
            written.add(line);
            written.read = end;
        } else if let Some(targets) = line.targets() {
            written.add(targets);
        }
    }
    written
}
