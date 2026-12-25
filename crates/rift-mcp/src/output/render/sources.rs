//! Text of a `sources` answer.

use rift_protocol::mcp_sources::SourcesToolResult;

use super::layout;
use crate::output::text::{TextError, TextWriter};

/// Writes each source in request order: `<address> | lines a-b | page p/n`, the context line, an
/// empty line, then the lines as they are, a blank line between two sources.
pub(super) fn render(out: &mut TextWriter, answer: &SourcesToolResult) -> Result<(), TextError> {
    for (index, source) in answer.sources.iter().enumerate() {
        if index > 0 {
            out.blank_line()?;
        }
        let head = format!(
            "{} | lines {}-{} | page {}/{}",
            source.source, source.first_line, source.last_line, source.page, source.pages
        );
        layout::element(out, &head, &layout::context_label(answer.context.as_ref()))?;
        out.raw_lines(0, &source.text)?;
    }
    Ok(())
}
