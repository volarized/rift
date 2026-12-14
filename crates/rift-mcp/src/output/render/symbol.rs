//! Text of one `symbols` hit.

use rift_protocol::documentation::{
    DocumentationContext, DocumentationHit, DocumentationReferenceHit,
};
use rift_protocol::read::{
    CoChangeTruncation, EdgeProvider, HistoryCommit, HistoryEdge, ProjectPath, SymbolHistory,
    SymbolLookupHit,
};
use rift_protocol::revision::{Revision, RevisionPoint};
use rift_protocol::symbol_read::{SymbolBinding, SymbolCandidatesResult};

use super::facts::{
    Facts, author_of, block_of, cut_hash, date_of, describe, location, spaced_name,
};
use super::layout::Lines;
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
    result: &SymbolCandidatesResult,
) -> Result<(), TextError> {
    match result {
        SymbolCandidatesResult::Unavailable { fqdn, reason } => {
            out.raw_line(0, fqdn.as_str())?;
            out.raw_line(0, &super::unavailable::line(*reason))
        }
        SymbolCandidatesResult::Candidates {
            fqdn,
            candidates,
            pagination,
        } => {
            out.raw_line(0, fqdn.as_str())?;
            if pagination.pages > 0 || pagination.page > 1 {
                out.raw_line(
                    0,
                    &format!("sources {}/{}:", pagination.page, pagination.pages),
                )?;
            }
            for candidate in candidates {
                out.raw_line(0, "candidate:")?;
                if let Some(binding) = &candidate.binding {
                    for (key, value) in binding.facts() {
                        Lines::new(out, 0, 1).line(0, &format!("{key}: {value}"))?;
                    }
                }
                for source in &candidate.sources {
                    out.raw_line(1, &source.uri.to_string())?;
                    Lines::new(out, 0, 1).line(1, &source.language.identity_segment())?;
                    for signature in &source.signatures {
                        Lines::new(out, 0, 1).verbatim(1, &signature.display)?;
                    }
                    for block in &source.documentation {
                        Lines::new(out, 0, 1).verbatim(1, &block.text)?;
                    }
                }
            }
            Ok(())
        }
    }
}

/// Appends the resolver facts of `binding`, one `key: value` fact each.
fn push_binding(facts: &mut Facts, binding: &SymbolBinding) {
    for (key, value) in binding.facts() {
        facts.push(&format!("{key}: {}", super::facts::quoted_value(value)));
    }
}

/// Appends how an occurrence was established and the exact target it binds.
fn push_evidence(
    facts: &mut Facts,
    entry: &rift_protocol::mcp_edges::EdgeEntry,
) -> Result<(), TextError> {
    facts.push(&super::facts::wire_name(&entry.derivation)?);
    if let Some(confidence) = entry.confidence {
        facts.push(&format!("confidence {confidence}"));
    }
    if let Some(binding) = &entry.target_binding {
        if let Some(range) = &binding.range {
            facts.push(&format!("scope {}-{}", range.start, range.end));
        }
        if let Some(source) = &binding.source {
            facts.push_value(&format!("scope {source}"));
        }
        if let Some(target) = &binding.facts {
            push_binding(facts, target);
        }
    }
    if let Some(producer) = &entry.producer {
        facts.push_value(&format!("{} {}", producer.name, producer.revision));
    }
    Ok(())
}

/// Writes the candidate edges of one address: each candidate's binding and sources, then one
/// line per edge with its kind, target and providers, and one indented line per occurrence.
pub(super) fn edges(
    out: &mut crate::output::text::TextWriter,
    result: &rift_protocol::mcp_edges::SymbolEdgesResult,
) -> Result<(), TextError> {
    use rift_protocol::mcp_edges::SymbolEdgesResult;

    match result {
        SymbolEdgesResult::Unavailable { fqdn, reason } => {
            out.raw_line(0, fqdn.as_str())?;
            out.raw_line(0, &super::unavailable::line(*reason))
        }
        SymbolEdgesResult::Candidates {
            fqdn,
            candidates,
            pagination,
            next_cursor,
        } => {
            out.raw_line(0, fqdn.as_str())?;
            if pagination.pages > 1 || pagination.page > 1 {
                out.raw_line(
                    0,
                    &format!("candidates {}/{}:", pagination.page, pagination.pages),
                )?;
            }
            if let Some(cursor) = next_cursor {
                out.raw_line(0, &format!("next_cursor: {cursor}"))?;
            }
            for candidate in candidates {
                out.raw_line(0, "candidate:")?;
                if let Some(binding) = &candidate.binding {
                    for (key, value) in binding.facts() {
                        Lines::new(out, 0, 1).line(0, &format!("{key}: {value}"))?;
                    }
                }
                for source in &candidate.sources {
                    out.raw_line(1, &source.to_string())?;
                }
                for edge in &candidate.edges {
                    let mut facts = Facts::default();
                    facts.push_value(&edge.kind.0);
                    // An incoming edge names its caller; an outgoing one, its own source.
                    match &edge.from_symbol {
                        Some(caller) => facts.push_value(caller.as_str()),
                        None => facts.push_value(&edge.from.to_string()),
                    }
                    if let Some(binding) = &edge.from_binding {
                        push_binding(&mut facts, binding);
                    }
                    facts.push_value(edge.to.as_str());
                    for provider in &edge.providers {
                        facts.push_value(match provider {
                            EdgeProvider::Static => "static",
                            EdgeProvider::Engine => "engine",
                            EdgeProvider::Lsp => "lsp",
                        });
                    }
                    Lines::new(out, 0, 1).line(0, facts.as_str())?;
                    for entry in &edge.entries {
                        let place = match (&entry.range, &entry.source) {
                            (Some(range), _) => format!("{}-{}", range.start, range.end),
                            (None, Some(source)) => source.to_string(),
                            (None, None) => String::new(),
                        };
                        let mut facts = Facts::default();
                        facts.push_value(&place);
                        if let Some(target) = &entry.target_source {
                            facts.push_value(&target.to_string());
                        }
                        push_evidence(&mut facts, entry)?;
                        Lines::new(out, 0, 1).line(1, facts.as_str())?;
                    }
                }
            }
            Ok(())
        }
    }
}
