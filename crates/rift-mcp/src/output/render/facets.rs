//! Text of a facets answer, with declaration source and observed edges.

use super::layout;
use crate::output::text::{TextError, TextWriter, quoted, visible};
use rift_protocol::mcp_facets::{Facet, SymbolFacets};
use rift_protocol::read::SymbolId;

pub(super) fn answer(out: &mut TextWriter, result: &SymbolFacets) -> Result<(), TextError> {
    let page = layout::page_fact(&result.pagination);
    for (index, declaration) in result.declarations.iter().enumerate() {
        declaration_text(
            out,
            &result.symbol,
            declaration,
            (index == 0).then_some(page.as_deref()).flatten(),
        )?;
    }
    if result.declarations.is_empty() {
        out.raw_line(0, &visible(result.symbol.as_str()))?;
        if let Some(page) = page {
            out.raw_line(0, &page)?;
        }
        out.raw_line(0, "No declaration source available.")?;
    }
    layout::selected_revision(out, Some(&result.revision))
}

fn declaration_text(
    out: &mut TextWriter,
    symbol: &SymbolId,
    declaration: &Facet,
    page: Option<&str>,
) -> Result<(), TextError> {
    let facet = &declaration.facet;
    let ordinal = facet.declaration.saturating_add(1);
    out.raw_line(
        0,
        &format!("facet {ordinal} of {}", visible(symbol.as_str())),
    )?;
    if let Some(page) = page {
        out.raw_line(0, page)?;
    }
    let unit = &facet.source.span.unit;
    let path = unit.project_path();
    let path = visible(path.as_deref().unwrap_or(unit.as_str()));
    out.raw_line(
        0,
        &format!(
            "declared in {} | bytes {}..{}",
            quoted(&path, &[" | "]),
            facet.range.start,
            facet.range.end
        ),
    )?;
    out.raw_line(0, "code:")?;
    out.raw_lines(1, &facet.source.text)?;
    out.raw_line(0, "edges:")?;
    for edge in &declaration.edges {
        layout::entry(
            out,
            0,
            &format!("{}: {}", edge.kind.0, edge.symbol.as_str()),
        )?;
    }
    Ok(())
}
