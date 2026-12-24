//! Text of the workspace orientation snapshot.

use rift_protocol::dependencies::PackageAvailability;
use rift_protocol::map::{MapLanguage, MapPackage, MapVersionKind, WorkspaceMap};
use rift_protocol::read::PathPattern;

use super::facts::{quoted_value, wire_name};
use super::layout::{Sections, counted};
use crate::output::text::{TextError, TextWriter};

/// Languages, directories, and entry points that help locate a starting point.
pub(super) fn answer(out: &mut TextWriter, map: &WorkspaceMap) -> Result<(), TextError> {
    out.raw_line(0, "workspace map")?;
    let mut sections = Sections::new(out);
    worktree_lines(&mut sections, map)?;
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

fn worktree_lines(sections: &mut Sections<'_>, map: &WorkspaceMap) -> Result<(), TextError> {
    if !map.worktrees.is_empty() {
        let indexed = map
            .worktrees
            .iter()
            .filter(|worktree| worktree.indexed)
            .count();
        sections.open(&format!(
            "worktrees ({indexed}/{} indexed)",
            map.worktrees.len()
        ))?;
        for worktree in &map.worktrees {
            let branch = worktree.branch.as_deref().unwrap_or("detached");
            let head = worktree.head.as_deref().unwrap_or("-");
            let head = &head[..head.len().min(8)];
            let state = if worktree.indexed {
                "indexed"
            } else {
                "not indexed"
            };
            sections.entry(
                0,
                &format!(
                    "context: {} | {} | {branch} | HEAD {head} | {state}",
                    worktree.context, worktree.folder,
                ),
            )?;
        }
    }
    Ok(())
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
