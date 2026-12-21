//! Text of the workspace orientation snapshot.

use std::borrow::Cow;

use percent_encoding::percent_decode_str;
use rift_protocol::dependencies::PackageAvailability;
use rift_protocol::map::{MapLanguage, MapPackage, MapVersionKind, MapWorktreeState, WorkspaceMap};
use rift_protocol::read::PathPattern;

use super::facts::{quoted_value, wire_name};
use super::layout::{Sections, counted};
use crate::output::text::{TextError, TextWriter};

/// Languages, directories, and entry points that help locate a starting point.
pub(super) fn answer(out: &mut TextWriter, map: &WorkspaceMap) -> Result<(), TextError> {
    out.raw_line(0, "workspace map")?;
    let mut older = Vec::new();
    {
        let mut sections = Sections::new(out);
        worktree_lines(&mut sections, &mut older, map)?;
    }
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
    let mut hubs = map.hubs.iter().filter(|hub| hub.references > 0).peekable();
    if hubs.peek().is_some() {
        sections.open("most referenced")?;
        for hub in hubs {
            sections.entry(
                0,
                &format!(
                    "{} | {}",
                    hub.symbol.as_str(),
                    counted(hub.references, "reference")
                ),
            )?;
        }
    }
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

fn worktree_lines(
    sections: &mut Sections<'_>,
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
    sections.open(&format!("worktrees ({indexed}/{total} indexed{newest})"))?;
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
        sections.entry(
            0,
            &format!(
                "context: {} | {} | {branch} | HEAD {head} | {state}",
                worktree.context, worktree.folder,
            ),
        )?;
    }
    Ok(())
}

/// The raw worktree name a `worktree=<name>` context value holds, percent-decoded.
fn worktree_name(context: &str) -> String {
    let encoded = context.strip_prefix("worktree=").unwrap_or(context);
    percent_decode_str(encoded).decode_utf8_lossy().into_owned()
}

/// `text` as one POSIX shell word: unchanged when it holds only `[A-Za-z0-9._/-]` and does
/// not start with `-`, else between single quotes with each `'` written as `'\''`.
pub(super) fn shell_word(text: &str) -> Cow<'_, str> {
    let safe = !text.is_empty()
        && !text.starts_with('-')
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-'));
    if safe {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(format!("'{}'", text.replace('\'', "'\\''")))
    }
}

/// The `rift index sync` command line that indexes the worktree called `name`. The
/// `--worktree=` form keeps a name that starts with `-` from reading as an option.
fn index_sync_command(name: &str) -> String {
    format!("rift index sync --worktree={}", shell_word(name))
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
    out.raw_line(
        0,
        "  Read them directly to trigger indexing, or run this command:",
    )?;
    out.raw_line(0, &format!("  {}", index_sync_command(first)))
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
    use std::process::Command;

    use super::{index_sync_command, shell_word, worktree_name, worktree_note};
    use crate::output::text::TextWriter;

    #[test]
    fn a_hostile_name_reaches_the_shell_as_one_argument() {
        let dir = std::env::temp_dir().join(format!("rift-shell-word-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        for name in ["a;touch x $(id) 'q'", "-rf", "a b", "it's"] {
            let command = index_sync_command(name);
            let script = command.replacen("rift", "printf '%s\\n'", 1);
            let out = Command::new("sh")
                .current_dir(&dir)
                .arg("-c")
                .arg(script)
                .output()
                .expect("sh runs");
            let printed = String::from_utf8(out.stdout).expect("utf8");
            assert_eq!(
                printed,
                format!("index\nsync\n--worktree={name}\n"),
                "{command}"
            );
        }
        assert!(!dir.join("x").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plain_names_stay_unquoted() {
        assert_eq!(shell_word("codex-1"), "codex-1");
        assert_eq!(shell_word("feat/a.b_c"), "feat/a.b_c");
        assert_eq!(shell_word("-rf"), "'-rf'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
    }

    #[test]
    fn the_note_decodes_the_context_before_quoting() {
        assert_eq!(worktree_name("worktree=a%3Bb%20%27q%27"), "a;b 'q'");
        let mut out = TextWriter::new();
        worktree_note(&mut out, &["codex-1".to_owned()], Some(2)).expect("note");
        assert!(
            out.finish()
                .ends_with("  rift index sync --worktree=codex-1\n")
        );
    }
}
