//! Text of `symbols` answers.

use std::fmt::Write as _;

use rift_protocol::identity::SourceTarget;
use rift_protocol::mcp_edges::{EdgeItem, EdgePage, EdgeWarning, SymbolEdges};
use rift_protocol::mcp_symbol::SymbolEntry;
use rift_protocol::read::EdgeProvider;

use crate::output::text::TextError;

/// The line after the context of a symbol whose standard library Rift does not read.
const UNREAD_LIBRARY: &str =
    "Rift does not read that library here, so it cannot check whether the symbol exists.";

/// The line of a package symbol whose declaration Rift cannot read.
const PACKAGE_DECLARATION_UNREADABLE: &str = "Rift cannot read its declaration now.";

/// The line after the context of a symbol that the project uses and does not declare.
const UNDECLARED: &str = "The project uses this symbol, and Rift finds no declaration of it there.";

/// Which edges stand under a symbol without a declaration in the project.
const LISTED_USES: &str = "Only uses that Rift's own analysis finds, or that a language engine \
     found before, are listed, and no edge that leaves it.";

pub(super) fn canonical(
    out: &mut crate::output::text::TextWriter,
    entry: &SymbolEntry,
    context: Option<&rift_protocol::context::AnswerContext>,
) -> Result<(), TextError> {
    let SymbolEntry {
        symbol,
        sources,
        library,
        unreadable,
        closest,
        page,
        pages,
        ..
    } = entry;
    if let Some(place) = unreadable {
        return unreadable_place(out, symbol, place, context);
    }
    if let Some(library) = library {
        if !entry.undeclared
            && rift_analysis::standard_library_of(symbol)
                .is_some_and(|standard| standard.name() == library.name)
        {
            return unread_library(out, symbol, library, context);
        }
        package_title(out, symbol, library, context)?;
        return out.raw_line(
            0,
            &format!("{PACKAGE_DECLARATION_UNREADABLE} `edges` lists its uses in the project."),
        );
    }
    if entry.undeclared {
        super::layout::element(out, symbol.as_str(), &super::layout::context_label(context))?;
        return out.raw_line(
            0,
            &format!("{UNDECLARED} `edges` lists its uses in the project."),
        );
    }
    let (Some(page), Some(pages)) = (page, pages) else {
        return missing(out, symbol, closest.as_deref().unwrap_or_default(), context);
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
            edge_rows(out, edges)?;
        }
        if let Some(preview) = &source.preview {
            indented(out, 2, "preview:")?;
            let shown = preview.split('\n').count();
            for line in preview.split('\n') {
                indented(out, 3, line)?;
            }
            if let Some(left) = source
                .lines
                .and_then(|lines| lines.checked_sub(u64::try_from(shown).ok()?))
                .filter(|left| *left > 0)
            {
                indented(
                    out,
                    3,
                    &format!(
                        "{} more lines: call `sources` with {}",
                        grouped(left),
                        source.source
                    ),
                )?;
            }
        }
    }
    Ok(())
}

/// Writes the `edges:` part of one source, nothing for a source without edges; kinds and
/// addresses line up across both directions.
fn edge_rows(
    out: &mut crate::output::text::TextWriter,
    edges: &rift_protocol::mcp_symbol::SourceEdges,
) -> Result<(), TextError> {
    let groups = [
        ("in", Some(&edges.incoming)),
        ("out", edges.outgoing.as_ref()),
    ];
    let shown = groups.map(|(_, group)| {
        group
            .map(|group| group.items.as_slice())
            .unwrap_or_default()
    });
    if shown.iter().all(|items| items.is_empty()) {
        return Ok(());
    }
    indented(out, 2, "edges:")?;
    let cells = shown
        .iter()
        .copied()
        .flatten()
        .map(|edge| {
            vec![
                Some(edge.kind.clone()),
                Some(edge.symbol.to_string()),
                place_in(edge.path.as_deref(), edge.line, edge.release.as_deref()),
            ]
        })
        .collect::<Vec<_>>();
    let lines = super::layout::aligned_rows(&cells);
    let (incoming_lines, outgoing_lines) = lines.split_at(shown[0].len());
    for ((direction, group), lines) in groups.into_iter().zip([incoming_lines, outgoing_lines]) {
        let Some(group) = group.filter(|group| !group.items.is_empty()) else {
            continue;
        };
        indented(
            out,
            3,
            &format!("{direction} {}/{}:", group.items.len(), group.total),
        )?;
        for line in lines {
            indented(out, 4, line)?;
        }
    }
    Ok(())
}

/// `count` with a comma between each group of three digits.
fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Writes `text` after `level` two-space indents, or an empty line for empty `text`.
pub(super) fn indented(
    out: &mut crate::output::text::TextWriter,
    level: usize,
    text: &str,
) -> Result<(), TextError> {
    if text.is_empty() {
        return out.raw_line(0, "");
    }
    out.raw_line(0, &format!("{}{text}", "  ".repeat(level)))
}

/// Writes the answer for an address in a standard library that Rift does not read.
fn unread_library(
    out: &mut crate::output::text::TextWriter,
    symbol: &rift_protocol::identity::SymbolAddress,
    library: &rift_protocol::symbol_read::SymbolLibrary,
    context: Option<&rift_protocol::context::AnswerContext>,
) -> Result<(), TextError> {
    let symbol = rift_core::excerpt(symbol.as_str());
    let library = library.to_string();
    super::layout::element(
        out,
        &format!(
            "{symbol} belongs to the standard library, {}.",
            rift_core::visible(&library)
        ),
        &super::layout::context_label(context),
    )?;
    out.raw_line(0, UNREAD_LIBRARY)
}

/// Names the package of a symbol whose declaration Rift cannot read.
fn package_title(
    out: &mut crate::output::text::TextWriter,
    symbol: &rift_protocol::identity::SymbolAddress,
    package: &rift_protocol::symbol_read::SymbolLibrary,
    context: Option<&rift_protocol::context::AnswerContext>,
) -> Result<(), TextError> {
    let package = package.to_string();
    super::layout::element(
        out,
        &format!("{symbol} belongs to {}.", rift_core::visible(&package)),
        &super::layout::context_label(context),
    )
}

/// Writes the answer for an address in a file or folder that Rift cannot open.
fn unreadable_place(
    out: &mut crate::output::text::TextWriter,
    symbol: &rift_protocol::identity::SymbolAddress,
    place: &rift_protocol::symbol_read::UnreadablePlace,
    context: Option<&rift_protocol::context::AnswerContext>,
) -> Result<(), TextError> {
    let symbol = rift_core::excerpt(symbol.as_str());
    let place = place.to_string();
    out.raw_line(
        0,
        &format!("{symbol} cannot be read: {}.", rift_core::visible(&place)),
    )?;
    for (label, context) in super::layout::context_label(context) {
        out.raw_line(0, &format!("{label}: {context}"))?;
    }
    Ok(())
}

/// Writes the answer for an address that does not exist: the sentence with the start of the
/// address and the context line, then the closest addresses, whole.
fn missing(
    out: &mut crate::output::text::TextWriter,
    symbol: &rift_protocol::identity::SymbolAddress,
    closest: &[rift_protocol::identity::SymbolAddress],
    context: Option<&rift_protocol::context::AnswerContext>,
) -> Result<(), TextError> {
    let symbol = rift_core::excerpt(symbol.as_str());
    let sentence = if closest.is_empty() {
        format!("{symbol} does not exist.")
    } else {
        format!("{symbol} does not exist. Closest:")
    };
    super::layout::element(out, &sentence, &super::layout::context_label(context))?;
    for address in closest {
        out.raw_line(0, address.as_str())?;
    }
    Ok(())
}

/// Writes the edges of one requested address: its title and context line, then one group for
/// each direction. Each row holds the kind, the other symbol, where that symbol is, and each
/// line where the relation is written; the columns line up across both directions. A page past
/// the last names itself and the number of pages.
pub(super) fn edges(
    out: &mut crate::output::text::TextWriter,
    entry: &SymbolEdges,
    context: Option<&rift_protocol::context::AnswerContext>,
) -> Result<(), TextError> {
    if let Some(place) = &entry.unreadable {
        unreadable_place(out, &entry.symbol, place, context)?;
        if !entry.undeclared {
            return Ok(());
        }
        out.raw_line(0, LISTED_USES)?;
    } else if let Some(closest) = &entry.closest {
        return missing(out, &entry.symbol, closest, context);
    } else if let Some(package) = &entry.library {
        if !entry.undeclared {
            return unread_library(out, &entry.symbol, package, context);
        }
        package_title(out, &entry.symbol, package, context)?;
        out.raw_line(
            0,
            &format!("{PACKAGE_DECLARATION_UNREADABLE} {LISTED_USES}"),
        )?;
    } else {
        super::layout::element(
            out,
            entry.symbol.as_str(),
            &super::layout::context_label(context),
        )?;
        if entry.undeclared {
            out.raw_line(0, &format!("{UNDECLARED} {LISTED_USES}"))?;
        }
    }
    if entry.page > entry.pages {
        out.raw_line(0, &format!("edges ({}/{}):", entry.page, entry.pages))?;
    } else {
        out.raw_line(0, "edges:")?;
    }
    let groups = [
        ("in", &entry.edges.incoming),
        ("out", &entry.edges.outgoing),
    ];
    let rows = groups
        .iter()
        .filter_map(|(_, group)| group.as_ref())
        .flat_map(|group| &group.items)
        .map(|edge| {
            let providers = (!edge.providers.is_empty()).then(|| {
                let names = edge
                    .providers
                    .iter()
                    .map(|provider| match provider {
                        EdgeProvider::Static => "static",
                        EdgeProvider::Engine => "engine",
                        EdgeProvider::Lsp => "lsp",
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("found by {names}")
            });
            vec![
                Some(edge.kind.clone()),
                Some(edge.symbol.to_string()),
                place_in(edge.path.as_deref(), edge.line, edge.release.as_deref()),
                Some(written_at(edge)),
                providers,
            ]
        })
        .collect::<Vec<_>>();
    let mut lines = super::layout::aligned_rows(&rows).into_iter();
    for (direction, group) in groups {
        let Some(group) = group.as_ref() else {
            continue;
        };
        if group.total > 0 {
            indented(out, 1, &format!("{direction} {}:", edge_count(group)))?;
        }
        for line in lines.by_ref().take(group.items.len()) {
            if group.total > 0 {
                indented(out, 2, &line)?;
            }
        }
    }
    Ok(())
}

/// The count of a group: `10/148` on the first page, `11-20/148` on a later one.
fn edge_count(group: &EdgePage) -> String {
    let shown = u64::try_from(group.items.len()).unwrap_or(u64::MAX);
    let total = group.total;
    match (group.first, shown) {
        (None, _) | (Some(_), 0) => format!("{shown}/{total}"),
        (Some(first), 1) => format!("{first}/{total}"),
        (Some(first), _) => format!("{first}-{}/{total}", first.saturating_add(shown - 1)),
    }
}

/// `path:line`, or the path alone; none without a path.
pub(super) fn place(path: Option<&str>, line: Option<u64>) -> Option<String> {
    match (path, line) {
        (Some(path), Some(line)) => Some(format!("{path}:{line}")),
        (Some(path), None) => Some(path.to_owned()),
        _ => None,
    }
}

/// `path:line in release`, or `path:line` for a place in the project; none without a path.
fn place_in(path: Option<&str>, line: Option<u64>, release: Option<&str>) -> Option<String> {
    let place = place(path, line)?;
    Some(match release {
        Some(release) => format!("{place} in {release}"),
        None => place,
    })
}

/// Writes the `warnings:` block of an `edges` answer: one line for each code, naming how many
/// library targets have no source and why. Nothing when the answer has no warning.
pub(super) fn edge_warnings(
    out: &mut crate::output::text::TextWriter,
    warnings: &[EdgeWarning],
) -> Result<(), TextError> {
    if warnings.is_empty() {
        return Ok(());
    }
    out.raw_line(0, "warnings:")?;
    for warning in warnings {
        if let EdgeWarning::CapabilityUnavailable { detail } = warning {
            indented(out, 1, &format!("{}: {detail}", warning.code()))?;
            continue;
        }
        let targets = warning.targets();
        let library = match warning {
            EdgeWarning::GlobalAnswerPending { .. } => "library",
            _ => "standard library",
        };
        let subject = if targets == 1 {
            format!("1 {library} target has no source")
        } else {
            format!("{targets} {library} targets have no source")
        };
        let reason = match (warning, warning.failure_class()) {
            (EdgeWarning::GlobalAnswerPending { .. }, _) => {
                "the global index had not answered yet, ask again".to_owned()
            }
            (_, None) => "set [global] enabled = true".to_owned(),
            (_, Some(class)) => format!(
                "the global index request failed: {}",
                serde_json::to_value(class)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default()
            ),
        };
        indented(out, 1, &format!("{}: {subject}; {reason}", warning.code()))?;
    }
    Ok(())
}

/// `at path:line` for each place the relation is written, and the source it reaches when the
/// other symbol has several.
fn written_at(edge: &EdgeItem) -> String {
    let places = edge
        .at
        .iter()
        .map(|at| {
            let path = match at.source.target() {
                SourceTarget::Path(path) => Some(path.as_str()),
                _ => None,
            };
            place(path, at.line).unwrap_or_else(|| at.source.to_string())
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut text = format!("at {places}");
    if edge.target.is_some()
        && let Some(reached) = place(edge.path.as_deref(), edge.line)
    {
        let _ = write!(text, " to {reached}");
    }
    text
}
