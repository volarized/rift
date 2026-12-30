//! One edited contribution in a thousand-file repository.

use rift_core::{SourceVisibility, TextFileInclusion};
use rift_history::fixture::{commit_all, init};
use rift_index::WorkspaceIndexLimits;
use rift_protocol::{
    change::{ChangeKind, ChangeSelection, LocalState},
    configuration::HistoryConfiguration,
};
use rift_server::{ReadService, local_change};
use std::{fmt::Write as _, fs, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
    )?;
    init(root.path());
    let mut modules = String::new();
    for number in 0..1000 {
        writeln!(modules, "pub mod file_{number};")?;
        fs::write(
            root.path().join(format!("file_{number}.rs")),
            format!("pub fn value_{number}() -> u32 {{ {number} }}\n"),
        )?;
    }
    fs::write(root.path().join("lib.rs"), modules)?;
    commit_all(root.path(), "capture modules");
    fs::write(
        root.path().join("file_500.rs"),
        "pub fn value_500() -> u32 { 1001 }\n",
    )?;
    let limits = WorkspaceIndexLimits::default();
    let current = ReadService::build(
        root.path(),
        limits,
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )?;
    let started = Instant::now();
    let answer = local_change(
        root.path(),
        &ChangeSelection {
            from: LocalState {
                revision: Some("HEAD".into()),
                ..Default::default()
            },
            to: LocalState::default(),
            ..Default::default()
        },
        (&current).into(),
        limits,
        &|| false,
    )?;
    eprintln!(
        "one-file change in 1000-file repository: {:?}",
        started.elapsed()
    );

    assert_eq!(answer.changes.len(), 1);
    assert_eq!(answer.changes[0].kind, ChangeKind::Modified);
    Ok(())
}
