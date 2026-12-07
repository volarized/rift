//! Real-binary contract of `rift skill install --path`: writes the same skill
//! bytes as `rift install claude`, `--remove` deletes only the `rift` folder,
//! and no agent settings or `.mcp.json` file is touched.

use crate::test_case;

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Output;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn rift(root: &Path, arguments: &[&str]) -> TestResult<Output> {
    let mut command = std::process::Command::new(
        std::env::var_os("CARGO_BIN_EXE_rift")
            .ok_or("test runner must provide CARGO_BIN_EXE_rift")?,
    );
    test_case::with_test_case_name(&mut command);
    Ok(command.args(arguments).current_dir(root).output()?)
}

fn require_success(output: &Output, what: &str) -> TestResult {
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{what} must succeed: status {:?}, stdout {:?}, stderr {:?}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
    .into())
}

fn entries(directory: &Path) -> TestResult<Vec<OsString>> {
    let mut names = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    Ok(names)
}

#[test]
fn skill_install_writes_the_bytes_install_claude_writes_and_nothing_else() -> TestResult {
    let claude = tempfile::tempdir()?;
    require_success(
        &rift(claude.path(), &["install", "claude"])?,
        "install claude",
    )?;
    let claude_skill = claude.path().join(".claude").join("skills").join("rift");

    let agent = tempfile::tempdir()?;
    let installed = rift(
        agent.path(),
        &["skill", "install", "--path", ".agents/skills"],
    )?;
    require_success(&installed, "skill install --path")?;
    assert!(
        String::from_utf8(installed.stdout)?.contains("wrote the rift skill to"),
        "the write must report its folder"
    );
    let agent_skill = agent.path().join(".agents").join("skills").join("rift");

    for file in [
        Path::new("SKILL.md"),
        &Path::new("references").join("tools.md"),
    ] {
        assert_eq!(
            fs::read(agent_skill.join(file))?,
            fs::read(claude_skill.join(file))?,
            "{} must match the bytes rift install claude writes",
            file.display()
        );
    }
    assert_eq!(entries(&agent_skill)?, ["SKILL.md", "references"]);
    assert_eq!(
        entries(agent.path())?,
        [".agents"],
        "skill install writes no .mcp.json and no agent settings"
    );
    Ok(())
}

#[test]
fn skill_install_remove_deletes_only_the_rift_folder() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let skills = root.join("skills");
    let neighbor = skills.join("other");
    fs::create_dir_all(&neighbor)?;
    fs::write(neighbor.join("SKILL.md"), "other skill")?;
    let mcp = r#"{"mcpServers": {"docs": {"command": "docs"}}}"#;
    fs::write(root.join(".mcp.json"), mcp)?;
    fs::create_dir(root.join(".claude"))?;
    fs::write(root.join(".claude").join("settings.json"), "{ not json")?;

    require_success(
        &rift(root, &["skill", "install", "--path", "skills"])?,
        "skill install --path",
    )?;
    assert!(skills.join("rift").join("SKILL.md").exists());

    let removed = rift(root, &["skill", "install", "--path", "skills", "--remove"])?;
    require_success(&removed, "skill install --remove")?;
    assert!(
        String::from_utf8(removed.stdout)?.contains("removed the rift skill from"),
        "the removal must report its folder"
    );
    assert_eq!(entries(&skills)?, ["other"]);
    assert_eq!(
        fs::read_to_string(neighbor.join("SKILL.md"))?,
        "other skill"
    );
    assert_eq!(fs::read_to_string(root.join(".mcp.json"))?, mcp);
    assert_eq!(
        fs::read_to_string(root.join(".claude").join("settings.json"))?,
        "{ not json"
    );

    require_success(
        &rift(root, &["skill", "install", "--path", "skills", "--remove"])?,
        "repeated skill install --remove",
    )?;
    assert!(skills.exists(), "the skills folder itself must stay");
    Ok(())
}

#[test]
fn skill_install_refuses_a_file_at_the_rift_path_and_keeps_it() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let skills = root.join("skills");
    fs::create_dir(&skills)?;
    fs::write(skills.join("rift"), "not a skill folder")?;

    for arguments in [
        &["skill", "install", "--path", "skills"][..],
        &["skill", "install", "--path", "skills", "--remove"][..],
    ] {
        let refused = rift(root, arguments)?;
        assert!(!refused.status.success(), "{arguments:?} must refuse");
        let stderr = String::from_utf8(refused.stderr)?;
        assert!(
            !stderr.contains("claude"),
            "{arguments:?} must report without naming another command: {stderr}"
        );
        assert_eq!(
            fs::read_to_string(skills.join("rift"))?,
            "not a skill folder"
        );
    }
    assert_eq!(entries(&skills)?, ["rift"]);
    Ok(())
}

#[cfg(unix)]
#[test]
fn skill_install_remove_unlinks_a_symlinked_rift_folder_and_keeps_its_target() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let target = root.join("elsewhere");
    fs::create_dir(&target)?;
    fs::write(target.join("data"), "kept")?;
    let skills = root.join("skills");
    fs::create_dir(&skills)?;
    std::os::unix::fs::symlink(&target, skills.join("rift"))?;

    require_success(
        &rift(root, &["skill", "install", "--path", "skills", "--remove"])?,
        "skill install --remove",
    )?;
    assert!(entries(&skills)?.is_empty(), "the link itself must go");
    assert_eq!(entries(&target)?, ["data"]);
    assert_eq!(fs::read_to_string(target.join("data"))?, "kept");
    Ok(())
}
