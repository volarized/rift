//! Text of tool answers and execution errors, written through [`TextWriter`].
//!
//! Each answer type implements [`Render`]. [`text_of`] renders an answer under a byte limit.
//! Search writes a plain-text table with its row range and page. An exact symbol read opens
//! with its canonical identity, then declaration contributions and the selected sections.
//! Text copied from a declaration keeps its own whitespace after the layout indent.
//! Other tool and resource layouts live in the modules below.

mod error;
mod facts;
mod flow;
mod layout;
mod map;
mod query;
mod search;
mod symbol;
mod unavailable;
mod walk;

use rift_protocol::error::ErrorData;
use rift_protocol::search::SearchResult;

use super::text::{TextError, TextWriter};
use super::warnings::record_warnings;
use layout::Page;

pub(crate) use query::{QueryDisplay, QueryOutput};

/// An answer that writes itself as text.
pub(crate) trait Render {
    /// Whether this typed answer reports a failed tool call.
    fn is_error(&self) -> bool {
        false
    }

    /// Whether this result carries a text block.
    fn has_text(&self) -> bool {
        true
    }

    /// Records read warnings before serialization to a client.
    fn log_warnings(&mut self) {}

    /// Keeps presentation context available to a proxy that qualifies the structured answer.
    fn metadata(&self) -> Result<Option<rmcp::model::MetaObject>, serde_json::Error> {
        Ok(None)
    }

    /// This answer read back from `structured`, its structured content after the typed
    /// addresses in it were renamed. `None` for an answer that keeps its addresses as written.
    fn reread(&self, _structured: &serde_json::Value) -> Option<Result<Self, serde_json::Error>>
    where
        Self: Sized,
    {
        None
    }

    /// Writes this answer into `out`.
    ///
    /// # Errors
    ///
    /// Returns the first failure of `out`: overflow, an unsupported shape, or a `Serialize`
    /// failure.
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError>;
}

impl Render for rift_protocol::feedback::FeedbackResult {
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        out.raw_line(0, "Feedback submitted.")
    }
}

/// Renders `answer` as text.
///
/// # Errors
///
/// Returns the first failure of the renderer; a failure yields no text.
pub(crate) fn text_of<T: Render + ?Sized>(answer: &T) -> Result<String, TextError> {
    let mut out = TextWriter::new();
    answer.render(&mut out)?;
    Ok(out.finish())
}

impl Render for rift_protocol::change::ChangeResult {
    fn reread(&self, structured: &serde_json::Value) -> Option<Result<Self, serde_json::Error>> {
        Some(serde::Deserialize::deserialize(structured))
    }

    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        let page = Page {
            pagination: &self.pagination,
        };
        layout::answer_of(out, &page, self.changes.len(), |out| {
            let contexts = [("from", self.from.as_ref()), ("to", self.to.as_ref())];
            let contexts = contexts
                .iter()
                .filter_map(|(label, context)| context.map(|context| (*label, context)))
                .collect::<Vec<_>>();
            layout::context_lines(out, &contexts)?;
            for change in &self.changes {
                let value = serde_json::to_string(change)
                    .map_err(|error| TextError::Custom(error.to_string()))?;
                out.raw_line(0, &value)?;
            }
            Ok(())
        })
    }
}

impl Render for SearchResult {
    fn reread(&self, structured: &serde_json::Value) -> Option<Result<Self, serde_json::Error>> {
        Some(serde::Deserialize::deserialize(structured))
    }

    fn log_warnings(&mut self) {
        record_warnings(&mut self.warnings);
    }

    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        let Self {
            view,
            revision,
            results,
            pagination,
            ..
        } = self;
        let page = Page { pagination };
        search::answer(out, &page, results)?;
        layout::revision(out, revision.as_ref())?;
        if let Some(view) = view {
            out.raw_line(
                0,
                &format!("view {} | expires {}", view.id.as_str(), view.expires_at),
            )?;
        }
        Ok(())
    }
}

impl Render for rift_protocol::search_read::SearchReadResult {
    fn reread(&self, structured: &serde_json::Value) -> Option<Result<Self, serde_json::Error>> {
        Some(serde::Deserialize::deserialize(structured))
    }

    fn log_warnings(&mut self) {
        match self {
            Self::Results(result) => result.log_warnings(),
            Self::Unavailable(result) => result.log_warnings(),
        }
    }

    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        match self {
            Self::Results(result) => result.render(out),
            Self::Unavailable(result) => result.render(out),
        }
    }
}

impl Render for rift_protocol::search_read::SearchUnavailable {
    fn log_warnings(&mut self) {
        let Self::Unavailable { warnings, .. } = self;
        record_warnings(warnings);
    }

    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        let Self::Unavailable { reason, view, .. } = self;
        out.raw_line(0, &unavailable::line(*reason))?;
        if let Some(view) = view {
            out.raw_line(
                0,
                &format!("view {} | expires {}", view.id.as_str(), view.expires_at),
            )?;
        }
        Ok(())
    }
}

impl Render for ErrorData {
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        error::answer(out, self)
    }
}

impl Render for rift_protocol::map::WorkspaceMap {
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        map::answer(out, self)
    }
}

#[cfg(test)]
#[path = "render_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "resource_render_tests.rs"]
mod resource_tests;

impl Render for rift_protocol::symbol_read::SymbolCandidatesResult {
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        symbol::canonical(out, self, None)
    }
}

impl Render for rift_protocol::mcp_symbol::SymbolsResult {
    fn reread(&self, structured: &serde_json::Value) -> Option<Result<Self, serde_json::Error>> {
        Some(serde::Deserialize::deserialize(structured))
    }

    fn log_warnings(&mut self) {
        record_warnings(&mut self.warnings);
    }
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        for (index, symbol) in self.symbols.iter().enumerate() {
            if index > 0 {
                out.blank_line()?;
            }
            symbol::canonical(out, symbol, self.context.as_ref())?;
        }
        Ok(())
    }
}

impl Render for rift_protocol::mcp_edges::EdgesResult {
    fn reread(&self, structured: &serde_json::Value) -> Option<Result<Self, serde_json::Error>> {
        Some(serde::Deserialize::deserialize(structured))
    }

    fn log_warnings(&mut self) {
        record_warnings(&mut self.warnings);
    }

    /// Writes the candidate edges of each requested address in request order, a blank line
    /// between two addresses.
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        for (index, symbol) in self.symbols.iter().enumerate() {
            if index > 0 {
                out.blank_line()?;
            }
            symbol::edges(out, symbol, self.context.as_ref())?;
        }
        Ok(())
    }
}

impl Render for rift_protocol::mcp_flows::FlowsToolResult {
    fn reread(&self, structured: &serde_json::Value) -> Option<Result<Self, serde_json::Error>> {
        Some(serde::Deserialize::deserialize(structured))
    }

    fn log_warnings(&mut self) {
        record_warnings(self.warnings_mut());
    }

    /// Writes one block per flow, a blank line between two flows: the title, the context line,
    /// an empty line, then the steps. Without a flow, names the requested pair and each symbol
    /// whose calls have several possible targets.
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        use rift_protocol::mcp_flows::FlowsToolResult;
        use rift_protocol::symbol_read::SymbolUnavailableReason;

        let (from, to) = self.endpoints();
        let (from, to) = (flow::endpoint(from), flow::endpoint(to));
        let context = layout::context_label(self.context());
        let no_flow = format!("no flow from {from} to {to}");
        match self {
            FlowsToolResult::Unavailable {
                reason: SymbolUnavailableReason::NoResultsFound,
                several_targets,
                ..
            } => {
                out.raw_line(0, &no_flow)?;
                for (label, context) in &context {
                    out.raw_line(0, &format!("{label}: {context}"))?;
                }
                if !several_targets.is_empty() {
                    out.blank_line()?;
                    flow::several_targets(out, several_targets)?;
                }
            }
            FlowsToolResult::Unavailable { reason, .. } => {
                layout::element(out, &format!("flows from {from} to {to}"), &context)?;
                out.raw_line(0, &unavailable::line(*reason))?;
            }
            FlowsToolResult::Flows {
                flows, page, more, ..
            } => {
                if flows.is_empty() {
                    layout::element(out, &no_flow, &context)?;
                }
                for (index, candidate) in flows.iter().enumerate() {
                    if index > 0 {
                        out.blank_line()?;
                    }
                    flow::flow(out, index.saturating_add(1), self.context(), candidate)?;
                }
                if *more {
                    out.raw_line(0, &format!("next page {}", page.saturating_add(1)))?;
                }
            }
        }
        let (FlowsToolResult::Unavailable { revision, .. }
        | FlowsToolResult::Flows { revision, .. }) = self;
        layout::selected_revision(out, Some(revision))?;
        Ok(())
    }
}
