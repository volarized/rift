//! Text of a facets answer, with declaration source and observed edges.

use super::layout::{self, Lines};
use super::symbol;
use crate::output::text::{TextError, TextWriter, quoted, visible};
use rift_protocol::mcp_facets::{Facet, SymbolFacets};
use rift_protocol::read::SymbolFqdn;

pub(super) fn answer(out: &mut TextWriter, result: &SymbolFacets) -> Result<(), TextError> {
    let page = layout::page_fact(&result.pagination);
    for (index, declaration) in result.declarations.iter().enumerate() {
        declaration_text(
            out,
            &result.fqdn,
            declaration,
            (index == 0).then_some(page.as_deref()).flatten(),
        )?;
    }
    if result.declarations.is_empty() {
        out.raw_line(0, &visible(result.fqdn.as_str()))?;
        if let Some(page) = page {
            out.raw_line(0, &page)?;
        }
        out.raw_line(0, "No declaration source available.")?;
    }
    layout::selected_revision(out, Some(&result.revision))
}

fn declaration_text(
    out: &mut TextWriter,
    symbol: &SymbolFqdn,
    declaration: &Facet,
    page: Option<&str>,
) -> Result<(), TextError> {
    let facet = &declaration.facet;
    out.raw_line(0, &format!("facet of {}", visible(symbol.as_str())))?;
    if let Some(page) = page {
        out.raw_line(0, page)?;
    }
    let unit = &facet.span.unit;
    let path = unit.project_path();
    let path = visible(path.as_deref().unwrap_or(unit.as_str()));
    out.raw_line(
        0,
        &format!(
            "declared in {} | bytes {}..{}",
            quoted(&path, &[" | "]),
            facet.span.range.start,
            facet.span.range.end
        ),
    )?;
    out.raw_line(0, "code:")?;
    out.raw_lines(1, &facet.source.text)?;
    if declaration.edges.is_empty() {
        return Ok(());
    }
    out.raw_line(0, "edges:")?;
    symbol::edge_directions(
        &mut Lines::new(out, 0, 1),
        symbol::EdgeDirection::listed(&declaration.edges),
    )
}
