use rift_error::RiftError;
use rift_protocol::dependencies::{PackageAvailability, PackageContextEntry, PackageSelector};
use rift_protocol::read::{CommitAuthor, ProjectPath};

use super::*;

fn commit(path: &str) -> HistoryCommit {
    HistoryCommit {
        revision: Revision::commit(&"1f2080e4".repeat(5)).expect("a commit id"),
        path: ProjectPath(path.to_owned()),
        timestamp: "2026-08-21T14:03:22+00:00".to_owned(),
        summary: None,
        author: CommitAuthor {
            name: "Alice".to_owned(),
            email: "alice@example.com".to_owned(),
        },
    }
}

fn symbol(name: &str) -> SymbolFqdn {
    SymbolFqdn::parse(&(format!("rift://symbol/local/~/rust/app/{name}")))
        .expect("canonical symbol FQDN")
}

fn key(_path: &str, name: &str) -> SymbolFqdn {
    symbol(name)
}
fn keys(prefix: &str, count: usize) -> Vec<SymbolFqdn> {
    (0..count)
        .map(|index| symbol(&format!("{prefix}{index}")))
        .collect()
}

#[test]
fn every_stored_change_answers_its_commit_edge() {
    let edges = [
        HistoryEdge::IntroducedIn {
            commit: commit("a.rs"),
        },
        HistoryEdge::RemovedIn {
            commit: commit("a.rs"),
        },
        HistoryEdge::ChangedIn {
            commit: commit("a.rs"),
        },
        HistoryEdge::RenamedFrom {
            commit: commit("a.rs"),
            from: ProjectPath("old.rs".to_owned()),
        },
    ];
    assert!(
        edges
            .iter()
            .all(|edge| edge_commit(edge) == Some(&commit("a.rs")))
    );
}

#[test]
fn partner_and_release_edges_name_no_commit() {
    let co_change = HistoryEdge::CoChanges {
        symbol: symbol("b"),
        commits: 1,
    };
    assert_eq!(edge_commit(&co_change), None);
    let release = HistoryEdge::IntroducedInRelease {
        revision: Revision::parse("rift://revision/cargo/demo@1.0.0").expect("release revision"),
    };
    assert_eq!(edge_commit(&release), None);
}

#[test]
fn a_tally_counts_each_bound_partner_once_per_commit_and_skips_itself() {
    let mut tally = CoChangeTally::new(symbol("a"));
    let first = [key("a.rs", "a"), key("b.rs", "b"), key("b.rs", "b")];
    tally.count_commit(&first);
    tally.count_commit(&[key("b.rs", "b"), key("c.rs", "c")]);
    let (edges, truncation) = tally.into_edges();
    assert_eq!(
        edges,
        [
            HistoryEdge::CoChanges {
                symbol: symbol("b"),
                commits: 2
            },
            HistoryEdge::CoChanges {
                symbol: symbol("c"),
                commits: 1
            },
        ],
        "most shared commits first; the symbol itself and unbound keys count toward nothing"
    );
    assert_eq!(truncation, None);
}

#[test]
fn a_commit_at_the_declaration_bound_counts_and_one_past_it_does_not() {
    let mut tally = CoChangeTally::new(symbol("a"));
    tally.count_commit(&keys("at", CO_CHANGE_COMMIT_DECLARATIONS_MAX));
    tally.count_commit(&keys("past", CO_CHANGE_COMMIT_DECLARATIONS_MAX + 1));
    let (edges, truncation) = tally.into_edges();
    assert_eq!(edges.len(), CO_CHANGE_SYMBOLS_MAX);
    assert_eq!(
        truncation,
        Some(CoChangeTruncation {
            commits_past_bound: 1,
            symbols_past_bound: u64::try_from(
                CO_CHANGE_COMMIT_DECLARATIONS_MAX - CO_CHANGE_SYMBOLS_MAX
            )
            .unwrap_or(u64::MAX),
        })
    );
}

#[test]
fn a_tally_at_the_symbol_bound_answers_every_partner_in_symbol_order() {
    let mut tally = CoChangeTally::new(symbol("a"));
    tally.count_commit(&keys("p", CO_CHANGE_SYMBOLS_MAX));
    let (edges, truncation) = tally.into_edges();
    assert_eq!(edges.len(), CO_CHANGE_SYMBOLS_MAX);
    assert_eq!(truncation, None);
    let symbols: Vec<&str> = edges
        .iter()
        .filter_map(|edge| match edge {
            HistoryEdge::CoChanges { symbol, .. } => Some(symbol.as_str()),
            _ => None,
        })
        .collect();
    let mut sorted = symbols.clone();
    sorted.sort_unstable();
    assert_eq!(symbols, sorted, "equal counts order by symbol");
}

fn entry(name: &str, registry: Option<&str>, version: Option<&str>) -> PackageContextEntry {
    let selector = match version {
        Some(version) => PackageSelector::Version(version.to_owned()),
        None => PackageSelector::Requirement("^1".to_owned()),
    };
    let mut entry =
        PackageContextEntry::new("cargo", name, selector, PackageAvailability::Canonical);
    entry.registry = registry.map(str::to_owned);
    entry
}

#[test]
fn the_served_tree_uses_each_pinned_release_once_in_release_order() -> Result<(), RiftError> {
    let workspace = Revision::tree("4e4e4e4e4e4e4e4e.1")?;
    let packages = [
        entry("serde", Some("crates.io"), Some("1.0.228")),
        entry("anyhow", Some("crates.io"), Some("1.0.99")),
        entry("serde", Some("crates.io"), Some("1.0.228")),
        entry("local", None, Some("0.1.0")),
        entry("ranged", Some("crates.io"), None),
        entry("odd", Some("crates.io"), Some("01.0")),
    ];
    let uses = revision_uses(&workspace, &packages);
    let releases: Vec<String> = uses.iter().map(|used| used.release.to_string()).collect();
    assert_eq!(
        releases,
        [
            "rift://revision/cargo/anyhow@1.0.99",
            "rift://revision/cargo/serde@1.0.228",
        ]
    );
    assert!(uses.iter().all(|used| used.workspace == workspace));
    Ok(())
}

#[test]
fn an_owner_whose_release_does_not_spell_back_answers_no_edge() -> Result<(), RiftError> {
    let workspace = Revision::tree("4e4e4e4e4e4e4e4e.1")?;
    let packages = [entry("bad/name", Some("crates.io"), Some("1.0.0"))];
    assert!(revision_uses(&workspace, &packages).is_empty());
    Ok(())
}
