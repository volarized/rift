//! The Rift skill writer `rift configure skill` uses: the skill comes from
//! [`rift_mcp::skill::generate`], and each file lands atomically.

use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use rift_error::{RiftError, errors};
use rift_mcp::skill::{SkillForm, TOOLS_REFERENCE_FILE};

/// Generates the skill from the served tool surface and writes it under
/// `skill_root`, replacing whatever was there. Each file lands through a
/// temp-file rename within its own directory, so a reader never observes a
/// partial write, and the rename target is always a regular file - never the
/// skills folder itself, which a workspace may symlink elsewhere.
pub(super) fn write_skill(skill_root: &Path) -> Result<(), RiftError> {
    let tools = rift_mcp::schema::tool_listing();
    let generated = rift_mcp::skill::generate(&tools, SkillForm::Installed).map_err(|missing| {
        errors::cli::configure_skill_template_missing_tool()
            .tool(missing.name)
            .error()
    })?;
    let references = skill_root.join("references");
    fs::create_dir_all(&references).map_err(|source| {
        errors::cli::configure_write_failed()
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
        Err(source) => errors::cli::configure_skill_remove_failed()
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
        errors::cli::configure_write_failed()
            .path(path)
            .source(source)
            .error()
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(failed)?;
    // A replaced file keeps its permissions; the temp file starts owner-only.
    if let Ok(metadata) = fs::metadata(path) {
        staged
            .as_file()
            .set_permissions(metadata.permissions())
            .map_err(failed)?;
    }
    staged.write_all(content.as_bytes()).map_err(failed)?;
    staged.as_file().sync_all().map_err(failed)?;
    staged.persist(path).map_err(|error| failed(error.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rift_mcp::skill::{SKILL_NAME, SkillForm, TOOLS_REFERENCE_FILE, generate};

    use super::{remove_skill, write_skill};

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
}
