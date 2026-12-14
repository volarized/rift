//! Line sink behind every rendered answer.
//!
//! [`TextWriter`] appends raw lines and returns the complete text. [`visible`] makes control
//! characters of a single-line fact readable.

use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::iter;

use serde::ser;

/// Ends every line.
const LINE_FEED: char = '\n';
/// Ends every line, as a string slice.
const LINE_END: &str = "\n";
/// Text of one indent level. Every indent this writer adds is a run of this unit; changing the
/// unit changes the indent of every answer. Text an answer copies, such as source, keeps its own
/// whitespace.
pub(crate) const INDENT_UNIT: &str = "\t";

/// Failure of a text write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TextError {
    /// The value has a shape compact text does not render.
    Unsupported(&'static str),
    /// A `Serialize` implementation reported its own failure.
    Custom(String),
}

impl fmt::Display for TextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(shape) => write!(formatter, "unsupported shape in text: {shape}"),
            Self::Custom(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for TextError {}

impl ser::Error for TextError {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::Custom(message.to_string())
    }
}

/// Collects raw lines.
#[derive(Default)]
pub(crate) struct TextWriter {
    output: String,
}

impl TextWriter {
    /// Starts an empty writer.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Writes `text` as one raw line indented by `indent` levels, each one [`INDENT_UNIT`].
    ///
    /// Empty text writes an empty line with no indent, so no line ends in an indent. `text` holds
    /// no line feed; [`Self::raw_lines`] splits a multi-line text.
    ///
    /// # Errors
    ///
    /// Never fails; the result joins the fallible renderers that call it.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "every renderer composes lines with `?` beside its fallible writes"
    )]
    pub(crate) fn raw_line(&mut self, indent: usize, text: &str) -> Result<(), TextError> {
        if !text.is_empty() {
            self.output.extend(iter::repeat_n(INDENT_UNIT, indent));
        }
        self.output.push_str(text);
        self.output.push_str(LINE_END);
        Ok(())
    }

    /// Writes each line of `text` as a raw line indented by `indent` levels, bytes unchanged.
    ///
    /// Text with `n` line feeds writes `n + 1` lines, so joining the lines with a line feed after
    /// removing the indent recovers `text` exactly.
    ///
    /// # Errors
    ///
    /// Fails like [`Self::raw_line`].
    pub(crate) fn raw_lines(&mut self, indent: usize, text: &str) -> Result<(), TextError> {
        for line in text.split(LINE_FEED) {
            self.raw_line(indent, line)?;
        }
        Ok(())
    }

    /// Writes one empty line.
    ///
    /// # Errors
    ///
    /// Fails like [`Self::raw_line`].
    pub(crate) fn blank_line(&mut self) -> Result<(), TextError> {
        self.raw_line(0, "")
    }

    /// Returns the text.
    pub(crate) fn finish(self) -> String {
        self.output
    }
}

/// Opens and closes a quoted value.
const QUOTE: char = '"';
/// Starts an escape inside a quoted value.
const BACKSLASH: char = '\\';

/// `text` between quotes when it holds one of `delimiters`, else `text` unchanged.
///
/// Inside the quotes each `"` and `\` is written after a `\`, so the closing quote is the first
/// unescaped `"`. A value without a delimiter stays bare, backslash and quote included.
pub(crate) fn quoted<'a>(text: &'a str, delimiters: &[&str]) -> Cow<'a, str> {
    if !delimiters.iter().any(|delimiter| text.contains(delimiter)) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len().saturating_add(2));
    out.push(QUOTE);
    for character in text.chars() {
        if matches!(character, QUOTE | BACKSLASH) {
            out.push(BACKSLASH);
        }
        out.push(character);
    }
    out.push(QUOTE);
    Cow::Owned(out)
}

/// `text` with each control character written as an escape, so one fact stays on one line.
///
/// The escapes are `\n`, `\r`, `\t`, and `\u{HEX}`. Other characters, backslash and quote
/// included, stay as they are; [`quoted`] escapes those inside a quoted value.
pub(crate) fn visible(text: &str) -> Cow<'_, str> {
    if !text.chars().any(char::is_control) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            LINE_FEED => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other if other.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", u32::from(other));
            }
            other => out.push(other),
        }
    }
    Cow::Owned(out)
}

#[cfg(test)]
#[path = "text_tests.rs"]
mod tests;
