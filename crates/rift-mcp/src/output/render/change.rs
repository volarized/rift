//! Text of `change` answers.

use rift_protocol::change::{ChangeEntry, ChangeKind, ChangeToolResult};

use super::layout::{aligned_rows, context_lines, counted, page_fact};
use super::symbol::{indented, place};
use crate::output::text::{TextError, TextWriter};

/// The side of a change that was present before it.
const BEFORE: &str = "before";
/// The side of a change that is present after it.
const AFTER: &str = "after";

/// Writes the answer: the title with its row range and page, the two states, then one head
/// and its side rows per change. Kinds line up across the heads, and sides and places across
/// the side rows, over the whole answer.
pub(super) fn answer(out: &mut TextWriter, answer: &ChangeToolResult) -> Result<(), TextError> {
    let pagination = &answer.pagination();
    let shown = answer.changes.len();
    if pagination.total == 0 {
        title_empty(out, shown, pagination)?;
    } else {
        let first = pagination.offset().saturating_add(1);
        let last = pagination.offset().saturating_add(shown);
        let range = match (shown, pagination.total) {
            (0, total) => format!("0 changes of {total}"),
            (1, 1) => "change 1".to_owned(),
            (1, total) => format!("change {first} of {total}"),
            (_, total) => format!("changes {first}-{last} of {total}"),
        };
        out.raw_line(
            0,
            &format!("{range} | page {}/{}", pagination.page, pagination.pages),
        )?;
    }
    let contexts = [("from", answer.from.as_ref()), ("to", answer.to.as_ref())];
    let contexts = contexts
        .iter()
        .filter_map(|(label, context)| context.map(|context| (*label, context)))
        .collect::<Vec<_>>();
    context_lines(out, &contexts)?;
    let heads = aligned_rows(
        &answer
            .changes
            .iter()
            .map(|change| vec![Some(kind(change.kind).to_owned()), Some(address(change))])
            .collect::<Vec<_>>(),
    );
    let sides = answer.changes.iter().map(sides).collect::<Vec<_>>();
    let mut side_lines = aligned_rows(
        &sides
            .iter()
            .flatten()
            .map(|side| {
                vec![
                    Some(format!(
                        "{:<width$} {}",
                        side.label,
                        side.place,
                        width = BEFORE.len()
                    )),
                    Some(side.source.clone()),
                ]
            })
            .collect::<Vec<_>>(),
    )
    .into_iter();
    for (head, sides) in heads.iter().zip(&sides) {
        indented(out, 0, head)?;
        for line in side_lines.by_ref().take(sides.len()) {
            indented(out, 1, &line)?;
        }
    }
    for warning in &answer.warnings {
        if let rift_protocol::read::ReadWarning::ManifestSyntax { path, line } = warning {
            out.raw_line(
                0,
                &format!("warning: {path} has a syntax error at line {line}"),
            )?;
        }
    }
    super::moving_sources(out, &answer.warnings)
}

/// The title of an answer with no change: the count, and the page when it lies past the last.
fn title_empty(
    out: &mut TextWriter,
    shown: usize,
    pagination: &rift_protocol::read::Pagination,
) -> Result<(), TextError> {
    let counted = counted(shown, "change");
    match page_fact(pagination) {
        Some(_) => out.raw_line(
            0,
            &format!("{counted} | page {}/{}", pagination.page, pagination.pages),
        ),
        None => out.raw_line(0, &counted),
    }
}

/// One side of a change: where its contribution is and the source that reads it.
struct Side {
    label: &'static str,
    place: String,
    source: String,
}

/// The sides a change has: `before` when it was present before, `after` when it is after.
fn sides(change: &ChangeEntry) -> Vec<Side> {
    if let Some(submodule) = &change.submodule {
        return [(BEFORE, &submodule.before), (AFTER, &submodule.after)]
            .into_iter()
            .filter_map(|(label, commit)| {
                Some(Side {
                    label,
                    place: submodule.path.clone(),
                    source: format!("commit {}", commit.as_ref()?),
                })
            })
            .collect();
    }
    [(BEFORE, &change.before), (AFTER, &change.after)]
        .into_iter()
        .filter_map(|(label, side)| {
            let side = side.as_ref()?;
            let path = (!side.path.is_empty()).then_some(side.path.as_str());
            Some(Side {
                label,
                place: place(path, side.line).unwrap_or_default(),
                source: side.source.to_string(),
            })
        })
        .collect()
}

/// The word that names how a change affected its contribution.
const fn kind(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Modified => "modified",
        ChangeKind::Added => "added",
        ChangeKind::Removed => "removed",
        ChangeKind::Unreadable => "unreadable",
    }
}

/// The symbol address of a change, or the source of its first side when it has none. A file, a
/// submodule, and a file or folder that cannot be read, are named by their paths.
fn address(change: &ChangeEntry) -> String {
    if let Some(path) = &change.unreadable_file {
        return format!("file {path} | cannot be read");
    }
    if let Some(path) = &change.unreadable_folder {
        return format!("folder {path} | cannot be read");
    }
    if let Some(submodule) = &change.submodule {
        let edited = if submodule.edited_files {
            " | edited files"
        } else {
            ""
        };
        return format!("submodule {}{edited}", submodule.path);
    }
    change.symbol.as_ref().map_or_else(
        || {
            change
                .after
                .as_ref()
                .or(change.before.as_ref())
                .map(|side| match side.source.range() {
                    Some(_) => side.source.to_string(),
                    None => format!("file {}", side.path),
                })
                .unwrap_or_default()
        },
        ToString::to_string,
    )
}
