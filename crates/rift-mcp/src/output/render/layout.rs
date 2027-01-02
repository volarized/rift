//! Counted sections of an answer, and the lines of one item.
//!
//! An answer is a sequence of sections. A section is one title line at column 0, then its
//! entries, each indented by one level. One level is one indent unit of the writer, a tab. A
//! counted title is `N noun`, in the singular for one.
//! No blank line separates a title from its entries, two entries, or two sections.
//!
//! The items of a tool answer are the entries of its first section. One item has no marker and
//! indents every line by one level. Several items each start with `[n] ` at one level and
//! indent their further lines by two. Single-line facts are written with control characters made
//! visible; multi-line text is written line by line, bytes unchanged.
//!
//! The hits an edge walk reached are the syntax elements of a tree, one entry of the section. A
//! syntax element under the root starts with a lead such as `↳ called`, one level deeper than the lines
//! of its parent, and indents its further lines by one more.

use std::fmt::Display;

use rift_protocol::read::Pagination;

use super::facts::FACT_SEPARATOR;
use crate::output::text::{TextError, TextWriter, visible};

/// Levels that indent an entry of a section.
const SECTION_INDENT: usize = 1;
/// Levels, past the section indent, that indent the further lines of one item among several.
const MARKER_INDENT: usize = 1;
/// Levels, past the head of a syntax element under the root, that indent its further lines and the heads
/// of the syntax elements under it.
const SYNTAX_ELEMENT_INDENT: usize = 1;
/// Noun counted by the title of the items of `search` and `symbols`.
const RESULT_NOUN: &str = "result";

/// Where an answer sits among its pages.
pub(super) struct Page<'a> {
    /// Page index and page count of the answer.
    pub(super) pagination: &'a Pagination,
}

/// The lines of one item, indented as its place in the answer requires.
pub(super) struct Lines<'a> {
    out: &'a mut TextWriter,
    indent: usize,
    /// Levels that indent the first line of the item.
    head_indent: usize,
    /// Text written before the first line: the marker of an item among several, or the lead of
    /// a tree syntax element.
    lead: Option<String>,
}

impl<'a> Lines<'a> {
    /// The lines of the item at `index` among `count` items.
    pub(super) fn new(out: &'a mut TextWriter, index: usize, count: usize) -> Self {
        let lead = (count > 1).then(|| format!("[{}] ", index.saturating_add(1)));
        Self {
            out,
            indent: item_indent(count),
            head_indent: SECTION_INDENT,
            lead,
        }
    }

    /// The lines of a tree syntax element `depth` levels under the root, behind `lead` when it has one.
    ///
    /// The root indents every line like a single item. A syntax element under it starts its head one level
    /// deeper than the lines of its parent and indents its further lines by one more.
    pub(super) fn walk_symbol(out: &'a mut TextWriter, depth: usize, lead: Option<String>) -> Self {
        let head_indent =
            SECTION_INDENT.saturating_add(SYNTAX_ELEMENT_INDENT.saturating_mul(depth));
        let indent = if depth == 0 {
            head_indent
        } else {
            head_indent.saturating_add(SYNTAX_ELEMENT_INDENT)
        };
        Self {
            out,
            indent,
            head_indent,
            lead,
        }
    }

    /// Writes the first line of the item, behind its marker or lead when it has one.
    ///
    /// Empty text writes no line for an item without either, and only the marker or lead for
    /// one that has it.
    pub(super) fn head(&mut self, text: &str) -> Result<(), TextError> {
        let text = visible(text);
        let text = text.trim_end_matches(' ');
        match self.lead.take() {
            Some(lead) => self
                .out
                .raw_line(self.head_indent, format!("{lead}{text}").trim_end()),
            None if text.is_empty() => Ok(()),
            None => self.out.raw_line(self.head_indent, text),
        }
    }

    /// Writes one single-line fact `extra` levels deeper than the item. Empty text writes nothing.
    pub(super) fn line(&mut self, extra: usize, text: &str) -> Result<(), TextError> {
        let text = visible(text);
        let text = text.trim_end_matches(' ');
        if text.is_empty() {
            return Ok(());
        }
        self.out.raw_line(self.indent.saturating_add(extra), text)
    }

    /// Writes one empty line.
    pub(super) fn blank(&mut self) -> Result<(), TextError> {
        self.out.blank_line()
    }

    /// Writes multi-line text line by line, `extra` levels deeper than the item, bytes
    /// unchanged.
    ///
    /// Empty text writes one empty line. Blank lines stay empty.
    pub(super) fn verbatim(&mut self, extra: usize, text: &str) -> Result<(), TextError> {
        self.out.raw_lines(self.indent.saturating_add(extra), text)
    }
}

/// Levels that indent the lines of an item among `count` items, its head excepted.
fn item_indent(count: usize) -> usize {
    if count > 1 {
        SECTION_INDENT.saturating_add(MARKER_INDENT)
    } else {
        SECTION_INDENT
    }
}

/// Writes a section of `count` results through `entries`.
pub(super) fn answer_of(
    out: &mut TextWriter,
    page: &Page<'_>,
    count: usize,
    entries: impl FnOnce(&mut TextWriter) -> Result<(), TextError>,
) -> Result<(), TextError> {
    let page_fact = page_fact(page.pagination);
    title(out, count, RESULT_NOUN, page_fact.as_deref())?;
    entries(out)
}

/// Writes each item under the title, with markers when there are several.
pub(super) fn items<T>(
    out: &mut TextWriter,
    items: &[T],
    item: impl Fn(&mut Lines<'_>, &T) -> Result<(), TextError>,
) -> Result<(), TextError> {
    for (index, entry) in items.iter().enumerate() {
        item(&mut Lines::new(out, index, items.len()), entry)?;
    }
    Ok(())
}

/// Writes the title of a counted section, then `fact` after the count when there is one.
pub(super) fn title(
    out: &mut TextWriter,
    count: usize,
    noun: &str,
    fact: Option<&str>,
) -> Result<(), TextError> {
    let counted = counted(count, noun);
    match fact {
        Some(fact) => out.raw_line(0, &format!("{counted}{FACT_SEPARATOR}{fact}")),
        None => out.raw_line(0, &counted),
    }
}

/// Writes one single-line entry of a section, `depth` levels under the section entries.
///
/// Control characters are made visible. Empty text writes nothing.
pub(super) fn entry(out: &mut TextWriter, depth: usize, text: &str) -> Result<(), TextError> {
    let text = visible(text);
    let text = text.trim_end_matches(' ');
    if text.is_empty() {
        return Ok(());
    }
    out.raw_line(SECTION_INDENT.saturating_mul(depth.saturating_add(1)), text)
}

/// The count of `count` things named `noun`, in the singular for one.
pub(super) fn counted<N: Copy + Display + PartialEq + From<u8>>(count: N, noun: &str) -> String {
    let plural = if count == N::from(1) { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

/// `page P/T` when the answer has several pages or lies past the last, else nothing.
pub(super) fn page_fact(pagination: &Pagination) -> Option<String> {
    if pagination.pages <= 1 && pagination.page == 1 {
        return None;
    }
    Some(format!(
        "page {}/{}, total {} results",
        pagination.page, pagination.pages, pagination.total
    ))
}

/// The named sections of a resource, directly under its header line.
pub(super) struct Sections<'a> {
    out: &'a mut TextWriter,
}

impl<'a> Sections<'a> {
    pub(super) fn new(out: &'a mut TextWriter) -> Self {
        Self { out }
    }

    /// Writes `title:` on its own line. Callers open a section only when it has entries.
    pub(super) fn open(&mut self, title: &str) -> Result<(), TextError> {
        self.out.raw_line(0, &format!("{title}:"))
    }

    /// Writes one single-line entry `depth` levels under the section entries.
    ///
    /// Control characters are made visible. Empty text writes nothing.
    pub(super) fn entry(&mut self, depth: usize, text: &str) -> Result<(), TextError> {
        entry(self.out, depth, text)
    }
}

/// Writes the `revision` line naming the point an answer was read at.
///
/// # Errors
///
/// Returns the first failure of the writer.
pub(super) fn revision(
    out: &mut TextWriter,
    revision: Option<&rift_protocol::revision::Revision>,
) -> Result<(), TextError> {
    match revision {
        Some(revision) => out.raw_line(0, &format!("revision {revision}")),
        None => Ok(()),
    }
}

/// ` | page P/T` when an answer lies past its last page, else nothing. An answer without a
/// page has none to lie past.
pub(super) fn past_end(page: u64, pages: u64) -> String {
    if pages > 0 && page > pages {
        format!(" | page {page}/{pages}")
    } else {
        String::new()
    }
}

/// Writes an answer element without content: its first line, then a `label: value` line for
/// each context it read.
///
/// # Errors
///
/// Returns the first failure of the writer.
pub(super) fn empty_element(
    out: &mut TextWriter,
    head: &str,
    contexts: &[(&str, &rift_protocol::context::AnswerContext)],
) -> Result<(), TextError> {
    out.raw_line(0, head)?;
    for (label, context) in contexts {
        out.raw_line(0, &format!("{label}: {context}"))?;
    }
    Ok(())
}

/// Writes the head of one answer element: its first line, a `label: value` line for each
/// context it read, then one empty line. The content follows from the left margin.
///
/// An element with no context writes its first line alone.
///
/// # Errors
///
/// Returns the first failure of the writer.
pub(super) fn element(
    out: &mut TextWriter,
    head: &str,
    contexts: &[(&str, &rift_protocol::context::AnswerContext)],
) -> Result<(), TextError> {
    out.raw_line(0, head)?;
    context_lines(out, contexts)
}

/// Writes a `label: value` line for each context an answer read, then one empty line.
/// No context writes nothing.
///
/// # Errors
///
/// Returns the first failure of the writer.
pub(super) fn context_lines(
    out: &mut TextWriter,
    contexts: &[(&str, &rift_protocol::context::AnswerContext)],
) -> Result<(), TextError> {
    for (label, context) in contexts {
        out.raw_line(0, &format!("{label}: {context}"))?;
    }
    if contexts.is_empty() {
        return Ok(());
    }
    out.blank_line()
}

/// The context line of an element, labelled `context`, when the answer names one.
pub(super) fn context_label(
    context: Option<&rift_protocol::context::AnswerContext>,
) -> Vec<(&'static str, &rift_protocol::context::AnswerContext)> {
    context
        .map(|context| (rift_protocol::context::CONTEXT_LABEL, context))
        .into_iter()
        .collect()
}

/// Maximum padding width shared by aligned rows and query tables. Longer cells print in full.
pub(super) const COLUMN_WIDTH_MAX: usize = 200;

/// The lines of one block of rows, with the columns lined up.
///
/// A cell is `None` when its column has no value for the row. Widths are counted per call in
/// characters, so pass every row of one block together: one edges block, one change answer, one
/// flow. A column with no value in any row is left out. A missing cell before a filled one is
/// blank padding so the next column still lines up. A row stops after its last filled cell,
/// which is never padded, so no line ends in a separator or spaces. A width is clamped to
/// `COLUMN_WIDTH_MAX`. Hidden characters of a cell stand as escapes, so a path keeps its row on
/// one line.
pub(super) fn aligned_rows(rows: &[Vec<Option<String>>]) -> Vec<String> {
    let rows = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.as_deref().map(visible))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths = (0..columns)
        .map(|column| {
            rows.iter()
                .filter_map(|row| row.get(column)?.as_deref())
                .map(|cell| cell.chars().count())
                .max()
                .unwrap_or(0)
                .min(COLUMN_WIDTH_MAX)
        })
        .collect::<Vec<_>>();
    let used = (0..columns)
        .filter(|&column| {
            rows.iter()
                .any(|row| row.get(column).is_some_and(Option::is_some))
        })
        .collect::<Vec<_>>();
    rows.iter()
        .map(|row| {
            let last = used
                .iter()
                .rev()
                .find(|&&column| row.get(column).is_some_and(Option::is_some));
            let mut line = String::new();
            let Some(&last) = last else {
                return line;
            };
            for &column in used.iter().filter(|&&column| column <= last) {
                if !line.is_empty() {
                    line.push_str(FACT_SEPARATOR);
                }
                let cell = row.get(column).and_then(Option::as_deref).unwrap_or("");
                line.push_str(cell);
                if column != last {
                    let pad = widths[column].saturating_sub(cell.chars().count());
                    line.extend(std::iter::repeat_n(' ', pad));
                }
            }
            line
        })
        .collect()
}
