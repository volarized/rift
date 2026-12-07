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
    assert_eq!(info["paths"][0]["symbols"], synced["symbols"], "{info}");
    assert_eq!(info["paths"][0]["edges"], synced["edges"], "{info}");
    Ok(())
}

/// Writes a `.rift` folder in `root` holding an index of `index_bytes`, a store file of
/// `store_bytes`, and the counts `symbols` and `edges`; returns the folder's total bytes.
fn indexed_project(
    root: &Path,
    index_bytes: usize,
    store_bytes: usize,
    symbols: u64,
) -> std::io::Result<u64> {
    let state = root.join(".rift");
    std::fs::create_dir_all(state.join("store"))?;
    std::fs::write(state.join("index"), vec![0_u8; index_bytes])?;
    std::fs::write(state.join("index-wal"), vec![0_u8; 64])?;
    std::fs::write(state.join("store").join("segment"), vec![0_u8; store_bytes])?;
    let counts = format!(
        r#"{{"revision":"r","symbols":{symbols},"edges":{}}}"#,
        symbols * 2
    );
    std::fs::write(state.join("index-counts.json"), &counts)?;
    let total = index_bytes + 64 + store_bytes + counts.len();
    Ok(u64::try_from(total).unwrap_or(u64::MAX))
}

#[test]
fn info_lists_every_served_project_with_its_own_size_and_counts() -> TestResult {
    let workspace = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let root = workspace.path().canonicalize()?;
    std::fs::write(
        root.join("rift.toml"),
        "[mcp.extra]\nalpha = \"alpha\"\nbeta = \"beta\"\n",
    )?;
    let mut expected = Vec::new();
    for (name, index_bytes, store_bytes, symbols) in [
        ("", 1_000, 200, 5),
        ("alpha", 3_000, 0, 7),
        ("beta", 500, 4_000, 11),
    ] {
        let project = root.join(name);
        std::fs::create_dir_all(&project)?;
        let bytes = indexed_project(&project, index_bytes, store_bytes, symbols)?;
        expected.push((project.canonicalize()?, bytes, symbols));
    }

    let info = json(&rift(&root, home.path(), &["index", "info", "--json"])?)?;
    let rows = info["paths"].as_array().cloned().unwrap_or_default();
    let listed: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                std::path::PathBuf::from(row["path"].as_str().unwrap_or_default()),
                row["bytes"].as_u64().unwrap_or_default(),
                row["symbols"].as_u64().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(listed, expected, "{info}");
    let bytes: u64 = expected.iter().map(|(_, bytes, _)| bytes).sum();
    assert_eq!(info["bytes"].as_u64(), Some(bytes), "{info}");

    let table = rift(&root, home.path(), &["index", "info", "--color", "always"])?;
    assert!(table.status.success(), "{table:?}");
    let table = String::from_utf8(table.stdout)?;
    assert!(table.contains(" paths, index sync "), "{table}");
    assert!(
        table
            .lines()
            .any(|line| line.contains("PATH") && line.contains("SIZE")),
        "{table}"
    );
    assert!(
        table.contains("23 symbols, 46 edges (3/3 paths)"),
        "{table}"
    );
    Ok(())
}

#[test]
fn installation_prompt_names_the_initial_sync_command() {
    let page = include_str!("../../../docs/content/docs/installation.mdx").replace("\r\n", "\n");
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
