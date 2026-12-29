//! Text of a `sources` answer.

use rift_protocol::error::ErrorCode;
use rift_protocol::mcp_sources::{SourceEntry, SourcesToolResult};

use super::layout;
use crate::output::text::{TextError, TextWriter, visible};

/// Writes each source in request order: `<address> | lines a-b | page p/n`, the context line, an
/// empty line, then the lines as they are, a blank line between two sources.
///
/// An address that could not be read is a sentence in place of that first line, and its reason in
/// place of the lines. A page past the last is its address and page, without lines.
pub(super) fn render(out: &mut TextWriter, answer: &SourcesToolResult) -> Result<(), TextError> {
    for (index, source) in answer.sources.iter().enumerate() {
        if index > 0 {
            out.blank_line()?;
        }
        let context = layout::context_label(source.context().or(answer.context.as_ref()));
        match source {
            SourceEntry::Lines(lines) => {
                if let (Some(first), Some(last)) = (lines.first_line, lines.last_line) {
                    let head = format!(
                        "{} | lines {first}-{last} | page {}/{}",
                        lines.source, lines.page, lines.pages
                    );
                    layout::element(out, &head, &context)?;
                    out.raw_lines(0, &lines.text)?;
                } else {
                    let past = layout::past_end(lines.page, lines.pages);
                    layout::empty_element(out, &format!("{}{past}", lines.source), &context)?;
                }
            }
            SourceEntry::Failed(failure) => {
                let verdict = if failure.code == ErrorCode::ResourceNotFound {
                    "does not exist."
                } else {
                    "could not be read."
                };
                let head = format!("{} {verdict}", failure.source);
                layout::element(out, &head, &context)?;
                for line in failure.message.split('\n') {
                    out.raw_line(0, &visible(line))?;
                }
            }
        }
    }
    Ok(())
}
