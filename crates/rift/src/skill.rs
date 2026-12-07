//! `rift skill install` writes and removes the Rift skill in any agent's skills
//! folder. The writer below is the only one: `rift install claude` writes its
//! Claude Code skill through it too.
//!
//! The skill comes from [`rift_mcp::skill::generate`]; each file lands atomically.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use clap::Subcommand;
use rift_error::{RiftError, errors};
use rift_mcp::skill::{SKILL_NAME, SkillForm, TOOLS_REFERENCE_FILE};

use crate::style::{Glyph, OutputStyle, Report, StatusLine};

#[derive(Debug, Subcommand)]
pub(super) enum SkillCommand {
    /// Write the Rift skill into the rift folder below an agent's skills folder.
    Install {
        /// The agent's skills folder, such as .agents/skills or .github/skills.
        #[arg(long, value_name = "DIR")]
        path: PathBuf,
        /// Delete the rift folder below the path instead of writing it.
        #[arg(long)]
        remove: bool,
    },
}

/// `rift skill install --json`: what a completed skill write or removal produces.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum SkillInstallOutcome {
    /// The skill was generated and written.
    Written { root: PathBuf },
    /// The skill folder was removed.
    Removed { root: PathBuf },
}

impl Report for SkillInstallOutcome {
    fn lines(&self, _style: OutputStyle) -> Vec<StatusLine> {
        vec![match self {
            Self::Written { root } => StatusLine::new(Glyph::Write)
                .text("wrote the rift skill to ")
                .value(root.display().to_string()),
            Self::Removed { root } => StatusLine::new(Glyph::Clean)
                .text("removed the rift skill from ")
                .value(root.display().to_string()),
        }]
    }

    fn json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_default()
    }
}

/// Runs one `rift skill` command against the given skills folder.
///
/// # Errors
///
/// Returns [`RiftError`] when the served tool surface no longer carries a tool
/// the decision table names, or the skill could not be written or removed.
pub(super) fn run(command: SkillCommand) -> Result<SkillInstallOutcome, RiftError> {
    let SkillCommand::Install { path, remove } = command;
    let root = path.join(SKILL_NAME);
    if remove {
        remove_skill(&root)?;
        Ok(SkillInstallOutcome::Removed { root })
    } else {
        write_skill(&root)?;
        Ok(SkillInstallOutcome::Written { root })
    }
}

/// Generates the skill from the served tool surface and writes it under
/// `skill_root`, replacing whatever was there. Each file lands through a
/// temp-file rename within its own directory, so a reader never observes a
/// partial write, and the rename target is always a regular file - never the
/// skills folder itself, which a workspace may symlink elsewhere.
pub(super) fn write_skill(skill_root: &Path) -> Result<(), RiftError> {
    let tools = rift_mcp::schema::tool_listing();
    let generated = rift_mcp::skill::generate(&tools, SkillForm::Installed).map_err(|missing| {
        errors::cli::install_template_missing_tool()
            .tool(missing.name)
            .error()
    })?;
    let references = skill_root.join("references");
    fs::create_dir_all(&references).map_err(|source| {
        errors::cli::install_write_failed()
            .path(references.clone())
            .source(source)
            .error()
    })?;
    write_atomic(&skill_root.join("SKILL.md"), &generated.skill_md)?;
    write_atomic(&references.join(TOOLS_REFERENCE_FILE), &generated.tools_md)
}

/// Removes the skill directory, tolerating one that was never written.
/// Removes only `skill_root` - the `rift` leaf - never the skills folder or
/// symlink above it.
pub(super) fn remove_skill(skill_root: &Path) -> Result<(), RiftError> {
    match fs::remove_dir_all(skill_root) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => errors::cli::install_remove_failed()
            .path(skill_root)
            .source(source)
            .fail(),
    }
}

/// Writes `content` to `path` through a sibling temp file, so a concurrent
/// reader sees either the previous content or the complete new content,
/// never a partial write.
pub(super) fn write_atomic(path: &Path, content: &str) -> Result<(), RiftError> {
    let failed = |source: io::Error| {
        errors::cli::install_write_failed()
            .path(path)
            .source(source)
            .error()
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(failed)?;
    staged.write_all(content.as_bytes()).map_err(failed)?;
    staged.as_file().sync_all().map_err(failed)?;
    staged.persist(path).map_err(|error| failed(error.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rift_mcp::skill::{SKILL_NAME, SkillForm, TOOLS_REFERENCE_FILE, generate};

    use super::{SkillInstallOutcome, remove_skill, write_skill};
    use crate::style::{OutputStyle, Report as _};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn write_skill_writes_both_files_and_reruns_byte_identical() -> TestResult {
        let directory = tempfile::tempdir()?;
        let skill_root = directory.path().join("skills").join(SKILL_NAME);
        let generated = generate(&rift_mcp::schema::tool_listing(), SkillForm::Installed)?;
        write_skill(&skill_root)?;
        let skill_md = fs::read_to_string(skill_root.join("SKILL.md"))?;
        let tools_md =
            fs::read_to_string(skill_root.join("references").join(TOOLS_REFERENCE_FILE))?;
        assert_eq!(skill_md, generated.skill_md);
        assert_eq!(tools_md, generated.tools_md);

        write_skill(&skill_root)?;
        assert_eq!(fs::read_to_string(skill_root.join("SKILL.md"))?, skill_md);
        Ok(())
    }

    #[test]
    fn remove_skill_tolerates_a_directory_that_was_never_written() -> TestResult {
        let directory = tempfile::tempdir()?;
        remove_skill(&directory.path().join("skills").join(SKILL_NAME))?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn write_skill_writes_through_a_symlinked_skills_directory_without_replacing_it() -> TestResult
    {
        let directory = tempfile::tempdir()?;
        let real_skills = directory.path().join(".agents").join("skills");
        fs::create_dir_all(&real_skills)?;
        fs::create_dir(directory.path().join(".claude"))?;
        let claude_skills = directory.path().join(".claude").join("skills");
        std::os::unix::fs::symlink(&real_skills, &claude_skills)?;

        write_skill(&claude_skills.join(SKILL_NAME))?;

        assert!(
            fs::symlink_metadata(&claude_skills)?
                .file_type()
                .is_symlink(),
            "the skills symlink itself must survive the write"
        );
        let generated = generate(&rift_mcp::schema::tool_listing(), SkillForm::Installed)?;
        assert_eq!(
            fs::read_to_string(real_skills.join(SKILL_NAME).join("SKILL.md"))?,
            generated.skill_md,
            "the write must land through the symlink, in the real directory"
        );
        Ok(())
    }

    #[test]
    fn skill_install_outcomes_print_their_glyph_lines_and_json() {
        let render = |outcome: &SkillInstallOutcome| -> Vec<String> {
            outcome
                .lines(OutputStyle::plain())
                .iter()
                .map(|line| line.render(OutputStyle::plain()))
                .collect()
        };
        let written = SkillInstallOutcome::Written {
            root: ".agents/skills/rift".into(),
        };
        assert_eq!(
            render(&written),
            ["✨ wrote the rift skill to .agents/skills/rift"]
        );
        assert_eq!(
            written.json(),
            serde_json::json!({"outcome": "written", "root": ".agents/skills/rift"})
        );
        let removed = SkillInstallOutcome::Removed {
            root: ".agents/skills/rift".into(),
        };
        assert_eq!(
            render(&removed),
            ["🧹 removed the rift skill from .agents/skills/rift"]
        );
        assert_eq!(
            removed.json(),
            serde_json::json!({"outcome": "removed", "root": ".agents/skills/rift"})
        );
    }
}
