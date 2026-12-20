//! Text of `symbols` answers.

use std::fmt::Write as _;

use rift_protocol::mcp_symbol::SymbolEntry;
use rift_protocol::read::EdgeProvider;
use rift_protocol::symbol_read::SymbolBinding;

use super::facts::Facts;
use super::layout::Lines;
use crate::output::text::TextError;

/// The line after the context of a symbol whose standard library Rift does not read.
const UNREAD_LIBRARY: &str =
    "Rift does not read that library here, so it cannot check whether the symbol exists.";

pub(super) fn canonical(
    out: &mut crate::output::text::TextWriter,
    entry: &SymbolEntry,
    context: Option<&rift_protocol::context::AnswerContext>,
) -> Result<(), TextError> {
    let SymbolEntry {
        symbol,
        sources,
        library,
        closest,
        page,
        pages,
        ..
    } = entry;
    if let Some(library) = library {
        super::layout::element(
            out,
            &format!("{symbol} belongs to the standard library, {library}."),
            &super::layout::context_label(context),
        )?;
        return out.raw_line(0, UNREAD_LIBRARY);
    }
    let (Some(page), Some(pages)) = (page, pages) else {
        let closest = closest.as_deref().unwrap_or_default();
        let sentence = if closest.is_empty() {
            format!("{symbol} does not exist.")
        } else {
            format!("{symbol} does not exist. Closest:")
        };
        super::layout::element(out, &sentence, &super::layout::context_label(context))?;
        for address in closest {
            out.raw_line(0, address.as_str())?;
        }
        return Ok(());
    };
    super::layout::element(out, symbol.as_str(), &super::layout::context_label(context))?;
    out.raw_line(0, &format!("sources ({page}/{pages}):"))?;
    for source in sources {
        indented(out, 1, &format!("{} :", source.source))?;
        if let Some(documentation) = &source.documentation {
            let mut lines = documentation.split('\n');
            indented(
                out,
                2,
                &format!("doc: {}", lines.next().unwrap_or_default()),
            )?;
            for line in lines {
                indented(out, 3, line)?;
            }
        }
        if let Some(edges) = &source.edges {
            indented(out, 2, "edges:")?;
            for (direction, group) in [("in", &edges.incoming), ("out", &edges.outgoing)] {
                if group.items.is_empty() {
                    continue;
                }
                indented(
                    out,
                    3,
                    &format!("{direction} {}/{}:", group.items.len(), group.total),
                )?;
                for edge in &group.items {
                    let mut row = format!("{} | {}", edge.kind, edge.symbol);
                    if let (Some(path), Some(line)) = (&edge.path, edge.line) {
                        let _ = write!(row, " | {path}:{line}");
                    }
                    indented(out, 4, &row)?;
                }
            }
        }
        if let Some(preview) = &source.preview {
            indented(out, 2, "preview:")?;
            for line in preview.split('\n') {
                indented(out, 3, line)?;
            }
        }
    }
    Ok(())
}

/// Writes `text` after `level` two-space indents, or an empty line for empty `text`.
fn indented(
    out: &mut crate::output::text::TextWriter,
    level: usize,
    text: &str,
) -> Result<(), TextError> {
    if text.is_empty() {
        return out.raw_line(0, "");
    }
    out.raw_line(0, &format!("{}{text}", "  ".repeat(level)))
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
    context: Option<&rift_protocol::context::AnswerContext>,
) -> Result<(), TextError> {
    use rift_protocol::mcp_edges::SymbolEdgesResult;

    let SymbolEdgesResult {
        fqdn,
        candidates,
        pagination,
        next_cursor,
    } = result;
    super::layout::element(out, fqdn.as_str(), &super::layout::context_label(context))?;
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
