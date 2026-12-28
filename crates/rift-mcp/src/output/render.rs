//! Text of tool answers and execution errors, written through [`TextWriter`].
//!
//! Each answer type implements [`Render`]. [`text_of`] renders an answer under a byte limit.
//! Search writes a plain-text table with its row range and page. An exact symbol read opens
//! with its canonical identity, then declaration contributions and the selected sections.
//! Text copied from a declaration keeps its own whitespace after the layout indent.
//! Other tool and resource layouts live in the modules below.

mod change;
mod error;
mod facts;
mod flow;
mod layout;
mod map;
mod query;
mod search;
mod sources;
mod symbol;
mod unavailable;
mod walk;

use rift_protocol::error::ErrorData;
use rift_protocol::search::SearchResult;

use super::policy::OutputPolicy;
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
        out.raw_line(
            0,
            "Thanks a lot! We value the feedback from our users and will review it thoroughly to improve Rift.",
        )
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

fn moving_sources(
    out: &mut TextWriter,
    warnings: &[rift_protocol::read::ReadWarning],
) -> Result<(), TextError> {
    for warning in warnings {
        if let rift_protocol::read::ReadWarning::SourceChanging { detail, .. } = warning {
            out.raw_line(0, &format!("warning: {detail}"))?;
        }
    }
    Ok(())
}

impl Render for rift_protocol::change::ChangeToolResult {
    fn log_warnings(&mut self) {
        record_warnings(&mut self.warnings);
    }

    fn reread(&self, structured: &serde_json::Value) -> Option<Result<Self, serde_json::Error>> {
        let max_results = self.max_results;
        Some(
            <Self as serde::Deserialize>::deserialize(structured).map(|mut answer| {
                answer.max_results = max_results;
                answer
            }),
        )
    }

    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        change::answer(out, self)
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
        moving_sources(out, &self.warnings)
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
        let Self::Unavailable {
            reason,
            view,
            warnings,
        } = self;
        out.raw_line(0, &unavailable::line(*reason))?;
        if let Some(view) = view {
            out.raw_line(
                0,
                &format!("view {} | expires {}", view.id.as_str(), view.expires_at),
            )?;
        }
        moving_sources(out, warnings)
    }
}

impl Render for ErrorData {
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        error::answer(out, self)
    }
}

impl Render for rift_protocol::map::WorkspaceMap {
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        map::answer(out, self, OutputPolicy::All)
    }
}

/// The workspace map for a reader that gets its text alone, with no JSON body beside it.
pub(crate) struct MapText<'map>(pub(crate) &'map rift_protocol::map::WorkspaceMap);

impl Render for MapText<'_> {
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        map::answer(out, self.0, OutputPolicy::Text)
    }
}

#[cfg(test)]
#[path = "render_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "resource_render_tests.rs"]
mod resource_tests;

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
        moving_sources(out, &self.warnings)
    }
}

impl Render for rift_protocol::mcp_edges::EdgesToolResult {
    fn reread(&self, structured: &serde_json::Value) -> Option<Result<Self, serde_json::Error>> {
        Some(serde::Deserialize::deserialize(structured))
    }

    fn log_warnings(&mut self) {
        record_warnings(&mut self.logged);
    }

    /// Writes the edges of each requested address in request order, a blank line between two
    /// addresses, then the warnings of the answer.
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        for (index, symbol) in self.symbols.iter().enumerate() {
            if index > 0 {
                out.blank_line()?;
            }
            symbol::edges(out, symbol, self.context.as_ref())?;
        }
        symbol::edge_warnings(out, &self.warnings)
    }
}

impl Render for rift_protocol::mcp_sources::SourcesToolResult {
    fn reread(&self, structured: &serde_json::Value) -> Option<Result<Self, serde_json::Error>> {
        Some(serde::Deserialize::deserialize(structured))
    }

    /// Writes each source in request order: its address, lines and page, the context line, an
    /// empty line, then its lines as they are, a blank line between two sources.
    fn render(&self, out: &mut TextWriter) -> Result<(), TextError> {
        sources::render(out, self)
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
        use rift_protocol::mcp_flows::{FlowsToolResult, accept_flows_page};

        let (from, to) = self.endpoints();
        let (from, to) = (flow::endpoint(from), flow::endpoint(to));
        let context = layout::context_label(self.context());
        match self {
            FlowsToolResult::Unavailable { reason, .. } => {
                layout::element(out, &format!("flows from {from} to {to}"), &context)?;
                out.raw_line(0, &unavailable::line(*reason))?;
            }
            FlowsToolResult::Flows {
                flows,
                total,
                page,
                pages,
                several_targets,
                ..
            } => {
                if flows.is_empty() {
                    let head = flow::no_flow((&from, &to), *total, (*page, *pages));
                    layout::empty_element(out, &head, &context)?;
                    if !several_targets.is_empty() {
                        out.blank_line()?;
                        flow::several_targets(out, several_targets)?;
                    }
                }
                for (index, candidate) in flows.iter().enumerate() {
                    if index > 0 {
                        out.blank_line()?;
                    }
                    flow::flow(out, index.saturating_add(1), self.context(), candidate)?;
                }
                // An answer without `pages` lists a full page, so another one can follow it.
                let follows = pages.map_or_else(
                    || {
                        let per_page = u64::try_from(flows.len()).unwrap_or(u64::MAX);
                        accept_flows_page(page.saturating_add(1), per_page).is_ok()
                    },
                    |pages| *page < pages,
                );
                if follows {
                    out.raw_line(0, &format!("next page {}", page.saturating_add(1)))?;
                }
            }
        }
        Ok(())
    }
}
