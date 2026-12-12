//! Text of one `symbols` hit.

use rift_protocol::documentation::{
    DocumentationContext, DocumentationHit, DocumentationReferenceHit,
};
use rift_protocol::mcp_edges::SymbolEdge;
use rift_protocol::mcp_symbol::{ContributionEdges, FoundSymbol, SymbolContribution, SymbolResult};
use rift_protocol::read::{
    CoChangeTruncation, HistoryCommit, HistoryEdge, ProjectPath, SymbolHistory, SymbolLookupHit,
    TraversalDirection,
};
use rift_protocol::revision::{Revision, RevisionPoint};

use super::facts::{
    Facts, author_of, block_of, cut_hash, date_of, describe, location, spaced_name,
};
use super::layout::{self, Lines};
use crate::output::text::TextError;

/// Levels that indent an entry under its section label.
const ENTRY_INDENT: usize = 1;
/// Levels that indent the lines under an entry.
const DETAIL_INDENT: usize = 2;
/// The member a history edge's wire object names its edge kind under.
const EDGE_TAG: &str = "edge";

/// Writes one `symbols` hit: the declaration, its place, then each requested section.
pub(super) fn hit(lines: &mut Lines<'_>, hit: &SymbolLookupHit) -> Result<(), TextError> {
    let SymbolLookupHit {
        symbol,
        path,
        unit,
        range,
        line,
        history,
        documentation,
    } = hit;
    let described = describe(symbol)?;
    lines.head(&described.declaration)?;
    lines.line(0, &location(path.as_ref(), unit.as_ref(), Some(*line)))?;
    match described.id {
        Some(id) => lines.line(0, id.as_str())?,
        None => lines.line(0, &format!("{}..{}", range.start, range.end))?,
    }
    lines.line(0, described.facts.as_str())?;
    for documentation_text in described.documentation {
        text_section(lines, &documentation_text.text)?;
    }
    if let Some(context) = documentation {
        context_section(lines, context)?;
    }
    if let Some(history) = history {
        history_section(lines, history, path.as_ref())?;
    }
    Ok(())
}

/// Writes one documentation text after a blank line. Whitespace-only text writes nothing.
fn text_section(lines: &mut Lines<'_>, text: &str) -> Result<(), TextError> {
    if text.trim().is_empty() {
        return Ok(());
    }
    lines.blank()?;
    lines.verbatim(0, text)
}

/// Writes each documentation reference with its excerpt.
fn context_section(lines: &mut Lines<'_>, context: &DocumentationContext) -> Result<(), TextError> {
    let DocumentationContext {
        documentation_revision: _,
        references,
        truncated,
        ..
    } = context;
    if references.is_empty() && !truncated {
        return Ok(());
    }
    lines.blank()?;
    lines.line(
        0,
        if *truncated {
            "documentation (truncated):"
        } else {
            "documentation:"
        },
    )?;
    for reference in references {
        reference_entry(lines, reference)?;
    }
    Ok(())
}

/// Writes the place and headings of a referenced block, and its excerpt when it has one.
fn reference_entry(
    lines: &mut Lines<'_>,
    reference: &DocumentationReferenceHit,
) -> Result<(), TextError> {
    let DocumentationReferenceHit {
        reference: _,
        documentation,
        excerpt,
    } = reference;
    let DocumentationHit {
        block,
        source: _,
        documentation_revision: _,
    } = documentation;
    let block = block_of(block);
    let mut facts = Facts::default();
    facts.push_value(&block.place);
    facts.push_value(&block.headings);
    lines.line(ENTRY_INDENT, facts.as_str())?;
    match excerpt.as_deref() {
        Some(excerpt) if !excerpt.is_empty() => lines.verbatim(DETAIL_INDENT, excerpt),
        Some(_) | None => Ok(()),
    }
}

/// Writes the history: one entry per edge, commit edges newest first, then co-changes, or
/// release edges newest release first.
fn history_section(
    lines: &mut Lines<'_>,
    history: &SymbolHistory,
    own_path: Option<&ProjectPath>,
) -> Result<(), TextError> {
    let SymbolHistory {
        symbol: _,
        edges,
        complete,
        co_changes_truncated,
    } = history;
    lines.blank()?;
    lines.line(
        0,
        if *complete {
            "history:"
        } else {
            "history (incomplete):"
        },
    )?;
    for edge in edges {
        edge_entry(lines, edge, own_path)?;
    }
    if let Some(CoChangeTruncation {
        commits_past_bound,
        symbols_past_bound,
    }) = co_changes_truncated
    {
        lines.line(
            ENTRY_INDENT,
            &format!(
                "co-changes truncated: {commits_past_bound} commits past bound, \
                 {symbols_past_bound} symbols past bound"
            ),
        )?;
    }
    Ok(())
}

/// Writes one edge. A commit edge reads date, commit, edge, the change or the path the
/// declaration came from, author, its path when the declaration lived elsewhere, and the
/// commit summary below; a co-change reads the other symbol and the shared commit count; a
/// release edge reads the release version, edge, and the change.
fn edge_entry(
    lines: &mut Lines<'_>,
    edge: &HistoryEdge,
    own_path: Option<&ProjectPath>,
) -> Result<(), TextError> {
    let mut facts = Facts::default();
    let mut detail = Facts::default();
    let commit = match edge {
        HistoryEdge::IntroducedIn { commit } | HistoryEdge::RemovedIn { commit } => commit,
        HistoryEdge::ChangedIn { commit, change } => {
            detail.push(&spaced_name(change)?);
            commit
        }
        HistoryEdge::RenamedFrom { commit, from } => {
            detail.push_value(&from.0);
            commit
        }
        HistoryEdge::CoChanges { symbol, commits } => {
            facts.push(&edge_name(edge)?);
            facts.push_value(symbol.as_str());
            facts.push(&format!("{commits} commits"));
            return lines.line(ENTRY_INDENT, facts.as_str());
        }
        HistoryEdge::IntroducedInRelease { revision }
        | HistoryEdge::RemovedInRelease { revision } => {
            return release_entry(lines, edge, revision, None);
        }
        HistoryEdge::ChangedInRelease { revision, change } => {
            return release_entry(lines, edge, revision, Some(&spaced_name(change)?));
        }
    };
    let HistoryCommit {
        revision,
        path,
        timestamp,
        summary,
        author,
    } = commit;
    facts.push_value(date_of(timestamp));
    facts.push_value(cut_hash(commit_spelling(revision)));
    facts.push(&edge_name(edge)?);
    facts.extend(&detail);
    facts.push_value(&author_of(author));
    if Some(path) != own_path {
        facts.push_value(&path.0);
    }
    lines.line(ENTRY_INDENT, facts.as_str())?;
    lines.line(DETAIL_INDENT, summary.as_deref().unwrap_or_default())
}

/// Writes one release edge: the release version, the edge, and the change it names.
fn release_entry(
    lines: &mut Lines<'_>,
    edge: &HistoryEdge,
    revision: &Revision,
    change: Option<&str>,
) -> Result<(), TextError> {
    let mut facts = Facts::default();
    facts.push_value(revision.release_version().unwrap_or_default());
    facts.push(&edge_name(edge)?);
    if let Some(change) = change {
        facts.push(change);
    }
    lines.line(ENTRY_INDENT, facts.as_str())
}

/// The wire tag of `edge` with underscores written as spaces, such as `introduced in`.
fn edge_name(edge: &HistoryEdge) -> Result<String, TextError> {
    serde_json::to_value(edge)
        .ok()
        .and_then(|value| {
            value
                .get(EDGE_TAG)?
                .as_str()
                .map(|name| name.replace('_', " "))
        })
        .ok_or(TextError::Unsupported("history edge without a wire tag"))
}

/// The commit id a history commit names; empty for a revision of another form, which a
/// history never answers.
fn commit_spelling(revision: &Revision) -> &str {
    match revision.point() {
        RevisionPoint::Commit(id) => id,
        RevisionPoint::Reference(_) | RevisionPoint::Release(..) | RevisionPoint::Tree(_) => "",
    }
}

pub(super) fn canonical(
    out: &mut crate::output::text::TextWriter,
    result: &SymbolResult,
) -> Result<(), TextError> {
    match result {
        SymbolResult::Found(found) => found_symbol(out, found),
        SymbolResult::Missing {
            symbol_not_found, ..
        } => {
            out.raw_line(0, &symbol_not_found.message)?;
            out.raw_line(0, "Please check you're passing the symbol name correctly.")?;
            if !symbol_not_found.alternatives.is_empty() {
                out.raw_line(0, "Here are some closest matches:")?;
                for candidate in &symbol_not_found.alternatives {
                    out.raw_line(0, &format!("- {}", candidate.fqdn.as_str()))?;
                }
            }
            Ok(())
        }
        SymbolResult::Unavailable {
            fqdn: id,
            revision,
            reason,
            ..
        } => {
            let mut lines = Lines::new(out, 0, 1);
            lines.head(&super::unavailable::line(*reason))?;
            lines.line(0, id.as_str())?;
            layout::selected_revision(out, revision.as_ref())
        }
    }
}

fn found_symbol(
    out: &mut crate::output::text::TextWriter,
    found: &FoundSymbol,
) -> Result<(), TextError> {
    let id = found
        .symbol
        .fqdn
        .as_ref()
        .ok_or(TextError::Unsupported("exact symbol without an identity"))?;
    out.raw_line(0, id.as_str())?;
    if let Some(page) = layout::page_fact(&found.pagination) {
        out.raw_line(0, &page)?;
    }
    let total = found.pagination.total;
    for declaration in &found.declarations {
        out.raw_line(0, "contribution:")?;
        declaration_section(&mut Lines::new(out, 0, 1), found, declaration)?;
    }

    let mut lines = Lines::new(out, 0, 1);
    if total == 0 {
        for block in &found.symbol.documentation {
            text_section(&mut lines, &block.text)?;
        }
    }
    if let Some(context) = &found.documentation {
        context_section(&mut lines, context)?;
    }
    if let Some(history) = &found.history {
        history_section(
            &mut lines,
            history,
            found
                .declarations
                .first()
                .and_then(|declaration| declaration.binding.path.as_ref()),
        )?;
    }
    layout::selected_revision(out, Some(&found.revision))
}

fn declaration_section(
    lines: &mut Lines<'_>,
    found: &FoundSymbol,
    declaration: &SymbolContribution,
) -> Result<(), TextError> {
    let binding = &declaration.binding;
    let mut facts = Facts::default();
    facts.push(&location(
        binding.path.as_ref(),
        binding.unit.as_ref(),
        Some(binding.line),
    ));
    facts.push(&format!(
        "bytes {}..{}",
        binding.range.start, binding.range.end
    ));
    lines.line(0, facts.as_str())?;
    if let Some(source) = &declaration.source {
        lines.line(0, "source:")?;
        lines.verbatim(1, &source.text)?;
    }
    for (index, documentation) in binding
        .documentation_indices
        .iter()
        .filter_map(|index| usize::try_from(*index).ok())
        .filter_map(|index| found.symbol.documentation.get(index))
        .filter(|documentation| !documentation.text.trim().is_empty())
        .enumerate()
    {
        if index == 0 {
            lines.line(0, "doc:")?;
        }
        lines.verbatim(1, &documentation.text)?;
    }
    edge_directions(lines, declaration.edges.iter().map(EdgeDirection::counted))
}

/// The closing line of a symbols answer that lists fewer edges than some direction holds.
pub(super) const EDGES_NOTE: &str = "note: to show more edges, use search or edges tool.";

/// Whether some contribution of `result` lists fewer edges than its direction holds.
pub(super) fn omits_edges(result: &SymbolResult) -> bool {
    match result {
        SymbolResult::Found(found) => found
            .declarations
            .iter()
            .flat_map(|declaration| &declaration.edges)
            .any(|direction| direction.shown < direction.total),
        SymbolResult::Missing { .. } | SymbolResult::Unavailable { .. } => false,
    }
}

/// One direction of edges as an answer lists them, with the details that answer has.
pub(super) struct EdgeDirection<'a> {
    direction: TraversalDirection,
    /// The edges listed and the edges known in this direction, when the answer counts them.
    count: Option<(u64, u64)>,
    edges: Vec<EdgeLine<'a>>,
}

/// One listed edge: its kind, the symbol at the other end, and where that symbol is declared,
/// empty when the answer does not place it.
struct EdgeLine<'a> {
    kind: &'a str,
    fqdn: &'a str,
    place: String,
}

impl<'a> EdgeDirection<'a> {
    /// A direction of a `symbols` declaration: counted, each symbol placed where known.
    pub(super) fn counted(edges: &'a ContributionEdges) -> Self {
        Self {
            direction: edges.direction,
            count: Some((edges.shown, edges.total)),
            edges: edges
                .edges
                .iter()
                .map(|edge| EdgeLine {
                    kind: &edge.kind.0,
                    fqdn: edge.fqdn.as_str(),
                    place: location(edge.path.as_ref(), edge.unit.as_ref(), edge.line),
                })
                .collect(),
        }
    }

    /// The directions of `edges`, `in` before `out`, in the order given within each; a
    /// direction without edges is left out. Neither counted nor placed.
    pub(super) fn listed(edges: &'a [SymbolEdge]) -> impl Iterator<Item = Self> {
        [TraversalDirection::In, TraversalDirection::Out]
            .into_iter()
            .map(|direction| Self {
                direction,
                count: None,
                edges: edges
                    .iter()
                    .filter(|edge| edge.direction == direction)
                    .map(|edge| EdgeLine {
                        kind: &edge.kind.0,
                        fqdn: edge.symbol.as_str(),
                        place: String::new(),
                    })
                    .collect(),
            })
            .filter(|direction| !direction.edges.is_empty())
    }
}

/// Writes each direction as `in:` or `out:`, followed by `shown/total` when counted, then one
/// line per edge: kind, the other symbol, and where it is declared when placed. The layout of
/// edges in every answer that lists them.
pub(super) fn edge_directions<'a>(
    lines: &mut Lines<'_>,
    directions: impl IntoIterator<Item = EdgeDirection<'a>>,
) -> Result<(), TextError> {
    for direction in directions {
        let name = match direction.direction {
            TraversalDirection::In => "in:",
            TraversalDirection::Out => "out:",
        };
        match direction.count {
            Some((shown, total)) => lines.line(0, &format!("{name} {shown}/{total}"))?,
            None => lines.line(0, name)?,
        }
        for edge in &direction.edges {
            let mut facts = Facts::default();
            facts.push_value(edge.kind);
            facts.push_value(edge.fqdn);
            facts.push(&edge.place);
            lines.line(1, facts.as_str())?;
        }
    }
    Ok(())
}

/// Writes the edges of one symbol: its identity, the edges grouped under `in:` and `out:`,
/// then the release or commit they were read at.
pub(super) fn edges(
    out: &mut crate::output::text::TextWriter,
    symbol: &rift_protocol::mcp_edges::SymbolEdges,
) -> Result<(), TextError> {
    use rift_protocol::mcp_edges::SymbolEdges;

    match symbol {
        SymbolEdges::Found { .. } => out.raw_line(0, symbol.fqdn().as_str())?,
        SymbolEdges::Missing { fqdn: id, .. } => {
            out.raw_line(0, &format!("symbol not found: {}", id.as_str()))?;
        }
        SymbolEdges::Unavailable {
            fqdn: id, reason, ..
        } => {
            out.raw_line(0, &super::unavailable::line(*reason))?;
            out.raw_line(0, id.as_str())?;
        }
    }
    let edges = symbol.edges();
    if !edges.is_empty() {
        out.raw_line(0, "edges:")?;
        edge_directions(&mut Lines::new(out, 0, 1), EdgeDirection::listed(edges))?;
    }
    layout::selected_revision(out, symbol.revision())
}
