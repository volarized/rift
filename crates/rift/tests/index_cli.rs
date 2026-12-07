//! Real-binary checks of `rift index`: the counts a sync reports equal what `rift index
//! info` reads afterwards, and the stage lines a pipe reads.

use crate::test_case;

use std::path::Path;
use std::process::{Command, Output};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn rift(root: &Path, home: &Path, arguments: &[&str]) -> std::io::Result<Output> {
    let binary = std::env::var_os("CARGO_BIN_EXE_rift").expect("test runner provides rift binary");
    let mut command = Command::new(binary);
    test_case::with_test_case_name(&mut command);
    command
        .args(arguments)
        .current_dir(root)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("LANG", "C.UTF-8")
        .env("WT_SESSION", "rift-index-cli")
        .env_remove("CI")
        .env_remove("CLICOLOR_FORCE")
        .output()
}

/// One git command in `root` with a fixed identity and signing off.
fn git(root: &Path, arguments: &[&str]) -> TestResult {
    let mut command = Command::new("git");
    for variable in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(variable);
    }
    let status = command
        .current_dir(root)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Rift Fixture",
            "-c",
            "user.email=fixture@rift.invalid",
        ])
        .args(arguments)
        .status()?;
    assert!(status.success(), "git {arguments:?}");
    Ok(())
}

fn json(output: &Output) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    assert!(output.status.success(), "{output:?}");
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn a_sync_reports_the_counts_info_reads_afterwards() -> TestResult {
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    git(root.path(), &["init", "-q"])?;
    std::fs::write(
        root.path().join("lib.rs"),
        "/// Lights the beacon.\npub fn beacon() {}\n\npub fn caller() {\n    beacon();\n}\n",
    )?;
    std::fs::write(
        root.path().join("README.md"),
        "# Beacon\n\nCall `beacon`.\n",
    )?;
    git(root.path(), &["add", "."])?;
    git(root.path(), &["commit", "-qm", "add source"])?;

    let piped = rift(root.path(), home.path(), &["index", "sync"])?;
    assert!(piped.status.success(), "{piped:?}");
    let stderr = String::from_utf8(piped.stderr)?;
    for stage in [
        "📦 source  indexed",
        "📦 docs    indexed",
        "🔍 history analyzed",
    ] {
        assert!(
            stderr
                .lines()
                .any(|line| line.starts_with("[rift][") && line.contains(stage)),
            "a pipe reads each finished stage once, timestamped: {stderr}"
        );
    }
    let stdout = String::from_utf8(piped.stdout)?;
    assert!(stdout.starts_with("✅ Indexed "), "{stdout}");

    let default = json(&rift(
        root.path(),
        home.path(),
        &["index", "sync", "--json"],
    )?)?;
    let synced = json(&rift(
        root.path(),
        home.path(),
        &["index", "sync", "--initial", "--json"],
    )?)?;
    assert_eq!(synced["command"], "index sync");
    assert_eq!(synced["outcome"], "synced");
    assert_eq!(default, synced);
    let symbols = synced["symbols"].as_u64().unwrap_or_default();
    assert!(symbols >= 2, "{synced}");

    let info = json(&rift(
        root.path(),
        home.path(),
        &["index", "info", "--json"],
    )?)?;
    assert_eq!(info["outcome"], "info");
    assert_eq!(info["worktrees"][0]["symbols"], synced["symbols"], "{info}");
    assert_eq!(info["worktrees"][0]["edges"], synced["edges"], "{info}");
    Ok(())
}

#[test]
fn installation_prompt_names_the_initial_sync_command() {
    let page = include_str!("../../../docs/content/docs/installation.mdx");
    let (_, configuration) = page
        .split_once("## MCP configuration\n")
        .expect("MCP setup");
    let (_, fenced) = configuration.split_once("```\n").expect("setup prompt");
    let (prompt, _) = fenced.split_once("\n```").expect("prompt end");
    assert_eq!(
        prompt,
        "Use the rift CLI to install the rift skill and launch the initial index sync via:\nrift index sync --initial"
    );
}
