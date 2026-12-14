use super::*;

fn two_deleted_files() -> TestResult<tempfile::TempDir> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    init(root);
    write(
        root,
        "Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\n[lib]\npath='from.rs'\n",
    )?;
    write(
        root,
        "from.rs",
        "pub fn travelled() {\n    let x = 1;\n}\npub fn stays() {}\n",
    )?;
    write(root, "drop.rs", "pub fn dropped() {}\n")?;
    commit_all(root, "introduce travelled");
    fs::remove_file(root.join("from.rs"))?;
    fs::remove_file(root.join("drop.rs"))?;
    write(
        root,
        "to.rs",
        "pub fn travelled() {\n    let x = 1;\n}\npub fn arrived() {}\n",
    )?;
    write(
        root,
        "Cargo.toml",
        "[package]\nname='app'\nversion='1.0.0'\n[lib]\npath='to.rs'\n",
    )?;
    commit_all(root, "move travelled");
    Ok(directory)
}

#[test]
fn history_collection_keeps_all_paths_and_selected_release_commits() -> TestResult {
    let directory = two_deleted_files()?;
    let root = directory.path();
    let record = head_record(&analysis(root, &HistoryConfiguration::default())?)?;
    assert!(!record.boundary);
    assert_eq!(record.contributions.len(), 6);
    git(root, &["tag", "v0.0.1", "HEAD~1"]);
    git(root, &["tag", "v0.0.2", "HEAD"]);
    git(root, &["tag", "v0.0.3", "HEAD^{tree}"]);
    let history = HistoryConfiguration {
        strategy: HistoryStrategy::Selective,
        releases: vec!["v*".to_owned()],
        ..HistoryConfiguration::default()
    };
    let plan = analysis(root, &history)?.plan(&HashMap::new())?;
    assert_eq!(plan.keep().len(), 2);
    Ok(())
}
