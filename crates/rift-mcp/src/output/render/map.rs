//! Text of the workspace orientation snapshot.

use percent_encoding::percent_decode_str;
use rift_core::index_sync_command;
use rift_protocol::dependencies::PackageAvailability;
use rift_protocol::map::{MapLanguage, MapPackage, MapVersionKind, MapWorktreeState, WorkspaceMap};
use rift_protocol::read::PathPattern;

use super::facts::{quoted_value, wire_name};
use super::layout::{Sections, aligned_rows, counted};
use super::symbol::indented;
use crate::output::policy::OutputPolicy;
use crate::output::text::{TextError, TextWriter, visible};
use crate::skill::USAGE_COUNT_QUERY;

/// How many of the most used symbols the text names. The JSON body holds every symbol.
const MOST_REFERENCED_SHOWN: usize = 20;

/// Languages, directories, and entry points that help locate a starting point. `output` is
/// what the reader gets of this answer: the text alone, or the JSON body as well.
pub(super) fn answer(
    out: &mut TextWriter,
    map: &WorkspaceMap,
    output: OutputPolicy,
) -> Result<(), TextError> {
    out.raw_line(0, "workspace map")?;
    let mut older = Vec::new();
    worktree_lines(out, &mut older, map)?;
    worktree_note(out, &older, map.worktree_limit)?;
    let mut sections = Sections::new(out);
    if !map.languages.is_empty() {
        sections.open("languages")?;
        let mut unused = Vec::new();
        for language in &map.languages {
            if language.has_indexed_content() {
                language_lines(&mut sections, language)?;
            } else {
                unused.push(language.language.identity_segment());
            }
        }
        if !unused.is_empty() {
            sections.entry(
                0,
                &format!("unused, but can be configured: [{}]", unused.join(", ")),
            )?;
        }
    }
    if !map.modules.is_empty() {
        sections.open("directories")?;
        for module in &map.modules {
            sections.entry(
                0,
                &format!("{} | {}", module.path.0, counted(module.files, "file")),
            )?;
        }
    }
    if !map.entry_points.is_empty() {
        sections.open("entry points")?;
        for symbol in &map.entry_points {
            sections.entry(0, symbol.as_str())?;
        }
    }
    most_referenced_lines(&mut sections, map, output)?;
    if !map.docs.is_empty() {
        sections.open("documentation")?;
        for path in &map.docs {
            sections.entry(0, &path.0)?;
        }
    }
    if !map.packages.is_empty() {
        sections.open("packages")?;
        for package in &map.packages {
            sections.entry(0, &package_line(package))?;
        }
    }
    if !map.recommendations.is_empty() {
        sections.open("language server recommendations")?;
        for recommendation in &map.recommendations {
            sections.entry(
                0,
                &format!(
                    "{} | {}",
                    recommendation.language.identity_segment(),
                    recommendation.root,
                ),
            )?;
            if let Some(install) = &recommendation.install {
                sections.entry(1, &format!("install once the user confirms: {install}"))?;
            }
            for command in &recommendation.commands {
                sections.entry(1, command)?;
            }
            for setting in &recommendation.settings {
                sections.entry(1, &format!("set in rift.toml: {setting}"))?;
            }
        }
    }
    if !map.languages.iter().any(MapLanguage::has_indexed_content)
        && map.modules.is_empty()
        && map.docs.is_empty()
    {
        out.raw_line(0, "No indexed files.")?;
    }
    Ok(())
}

fn most_referenced_lines(
    sections: &mut Sections<'_>,
    map: &WorkspaceMap,
    output: OutputPolicy,
) -> Result<(), TextError> {
    // Ranked by count, so the used symbols come first.
    let used = map.hubs.partition_point(|hub| hub.references > 0);
    if used > 0 {
        sections.open("most referenced")?;
        for hub in &map.hubs[..used.min(MOST_REFERENCED_SHOWN)] {
            sections.entry(
                0,
                &format!(
                    "{} | {}",
                    hub.symbol.as_str(),
                    counted(hub.references, "reference")
                ),
            )?;
        }
        if used > MOST_REFERENCED_SHOWN {
            match output {
                OutputPolicy::All => sections.entry(
                    0,
                    &format!("{} more in the JSON", used - MOST_REFERENCED_SHOWN),
                )?,
                OutputPolicy::Text => {
                    sections.entry(
                        0,
                        &format!(
                            "{MOST_REFERENCED_SHOWN} of {used} used symbols. Count the usages of \
                             another with `search`, its address inside `<>`:"
                        ),
                    )?;
                    sections.entry(1, USAGE_COUNT_QUERY)?;
                }
            }
        }
    }
    Ok(())
}

/// The worktree rows, with their columns lined up over the whole block.
fn worktree_lines(
    out: &mut TextWriter,
    out_note: &mut Vec<String>,
    map: &WorkspaceMap,
) -> Result<(), TextError> {
    if map.worktrees.is_empty() {
        return Ok(());
    }
    let total = map.worktrees.len();
    let indexed = map
        .worktrees
        .iter()
        .filter(|worktree| worktree.state == MapWorktreeState::Indexed)
        .count();
    let limit = map
        .worktree_limit
        .and_then(|limit| usize::try_from(limit).ok())
        .unwrap_or(usize::MAX);
    let newest = if total > limit {
        format!(", the {limit} newest")
    } else {
        String::new()
    };
    out.raw_line(
        0,
        &format!("worktrees ({indexed}/{total} indexed{newest}):"),
    )?;
    let mut rows = Vec::with_capacity(total);
    for (position, worktree) in map.worktrees.iter().enumerate() {
        let branch = worktree.branch.as_deref().unwrap_or("detached");
        let head = worktree.head.as_deref().unwrap_or("-");
        let head = &head[..head.len().min(8)];
        let state = match worktree.state {
            MapWorktreeState::Indexed => "indexed".to_owned(),
            MapWorktreeState::Indexing { percent } => format!("indexing {percent}%"),
            MapWorktreeState::Queued => "queued".to_owned(),
            MapWorktreeState::NotIndexed if position >= limit => {
                out_note.push(worktree_name(&worktree.context));
                "not indexed *".to_owned()
            }
            MapWorktreeState::NotIndexed => "not indexed".to_owned(),
        };
        let cells = [
            format!("context: {}", worktree.context),
            worktree.folder.clone(),
            branch.to_owned(),
            format!("HEAD {head}"),
            state,
        ];
        rows.push(
            cells
                .iter()
                .map(|cell| Some(visible(cell).into_owned()))
                .collect::<Vec<_>>(),
        );
    }
    for line in aligned_rows(&rows) {
        indented(out, 1, &line)?;
    }
    Ok(())
}

/// The raw worktree name a `worktree=<name>` context value holds, percent-decoded.
fn worktree_name(context: &str) -> String {
    let encoded = context.strip_prefix("worktree=").unwrap_or(context);
    percent_decode_str(encoded).decode_utf8_lossy().into_owned()
}

/// The note under the worktree rows that names the rows marked `*`.
fn worktree_note(
    out: &mut TextWriter,
    older: &[String],
    limit: Option<u32>,
) -> Result<(), TextError> {
    let (Some(first), Some(limit)) = (older.first(), limit) else {
        return Ok(());
    };
    out.raw_line(0, "")?;
    out.raw_line(
        0,
        &format!("* These worktrees weren't changed or read as recently as the {limit} newest,"),
    )?;
    out.raw_line(0, "  the number server.workspaces sets in rift.toml.")?;
    match index_sync_command(first) {
        Some(command) => {
            out.raw_line(
                0,
                "  Read them directly to trigger indexing, or run this command:",
            )?;
            out.raw_line(0, &format!("  {command}"))
        }
        None => out.raw_line(
            0,
            "  Read them directly to trigger indexing; a read with the worktree's context indexes it.",
        ),
    }
}

fn language_lines(sections: &mut Sections<'_>, language: &MapLanguage) -> Result<(), TextError> {
    sections.entry(
        0,
        &format!(
            "{}: {} | {}",
            language.language.identity_segment(),
            counted(language.files, "file"),
            counted(language.symbols, "symbol"),
        ),
    )?;
    language_patterns(sections, "include", &language.include)?;
    language_patterns(sections, "exclude", &language.exclude)?;
    sections.entry(1, &format!("enabled: {}", language.enabled))?;
    sections.entry(1, &format!("syntax: {}", language.syntax))?;
    sections.entry(1, &format!("execution: {}", language.execution))?;
    if let Some(lsp) = &language.lsp {
        sections.entry(
            1,
            &format!("lsp: {} | {}", lsp.process, wire_name(&lsp.state)?),
        )?;
    }
    Ok(())
}

fn language_patterns(
    sections: &mut Sections<'_>,
    label: &str,
    patterns: &[PathPattern],
) -> Result<(), TextError> {
    if patterns.is_empty() {
        return Ok(());
    }
    let values = patterns
        .iter()
        .map(|pattern| quoted_value(&pattern.0))
        .collect::<Vec<_>>();
    sections.entry(1, &format!("{label}: {}", values.join(", ")))
}

/// One package: its name and package manager, its availability when no public registry
/// serves it, the version stated for it, such as `Version: 1.98.1` or `Version: not
/// declared`, then the file that states it.
fn package_line(package: &MapPackage) -> String {
    let manager = if package.availability == PackageAvailability::Canonical {
        package.manager.clone()
    } else {
        let availability = serde_json::to_value(package.availability)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        format!("{} | {availability}", package.manager)
    };
    let label = match package.kind {
        MapVersionKind::Version | MapVersionKind::NotDeclared => "Version",
        MapVersionKind::Requirement => "Version requirement",
        MapVersionKind::Minimum => "Minimum version",
        MapVersionKind::Channel => "Channel",
    };
    let value = package.version.as_deref().unwrap_or("not declared");
    let mut line = format!("{} ({manager}) | {label}: {value}", package.name);
    if let Some(file) = &package.file {
        line.push_str(" | ");
        line.push_str(&file.0);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::{worktree_name, worktree_note};
    use crate::output::text::TextWriter;
    use rift_core::index_sync_command;

    #[test]
    fn a_hostile_name_prints_no_command() {
        for name in [
            "a;touch x",
            "$(id)",
            "it's",
            "\"q\"",
            "a&b",
            "a|b",
            "a%b",
            "-rf",
            "a b",
            "a\nb",
        ] {
            assert_eq!(index_sync_command(name), None, "{name:?}");
        }
        assert_eq!(
            index_sync_command("codex-1").as_deref(),
            Some("rift index sync --worktree=codex-1")
        );
    }

    #[test]
    fn an_encoded_newline_adds_no_line_and_no_command() {
        assert_eq!(worktree_name("worktree=a%0Ab"), "a\nb");
        let mut out = TextWriter::new();
        worktree_note(&mut out, &[worktree_name("worktree=a%0Ab")], Some(2)).expect("note");
        let text = out.finish();
        assert!(!text.contains("rift index sync"), "{text}");
        assert!(!text.contains("a\nb"), "{text}");
        assert!(
            text.ends_with("a read with the worktree's context indexes it.\n"),
            "{text}"
        );
    }

    #[test]
    fn the_note_names_the_command_of_a_plain_name() {
        let mut out = TextWriter::new();
        worktree_note(&mut out, &["codex-1".to_owned()], Some(2)).expect("note");
        assert!(
            out.finish()
                .ends_with("  rift index sync --worktree=codex-1\n")
        );
    }
}
