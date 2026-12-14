//! Compare incremental and cold read-service facts after file replacement and restore.
//!
//! Keep complete file digests, index documents, documentation metadata, and edge
//! reads in equality checks; the fixture must retain live files named only by the earlier tree.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use rift_core::{SourceVisibility, TextFileInclusion};
use rift_index::DatabaseName;
use rift_index::{
    DatabasePool, LexicalIndexLimits, LexicalSearchIndex, LexicalStamp, PathChanges,
    WorkspaceDatabase, WorkspaceIndex, WorkspaceIndexLimits, capture_changes,
};
use rift_protocol::identity::{SymbolAddress, SymbolFqdn};
use rift_protocol::{
    configuration::HistoryConfiguration, map::WorkspaceMap, read::MAX_RESULTS_DEFAULT,
    symbol_read::SymbolCandidatesParams,
};
use rift_server::ReadService;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
type EdgeRow = (String, String, String, String, u64, u64);

const SOURCE_A: &str = "pub struct Beacon;\npub fn old() {}\n";
const README_A: &str = "See [Beacon](src/lib.rs#Beacon).\n";
const SOURCE_B: &str = "pub struct Beacon;\npub fn new() {}\n";
const README_B: &str = "See [new](src/lib.rs#new).\n";

fn write_tree_a(root: &Path) -> TestResult {
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
    )?;
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/lib.rs"), SOURCE_A)?;
    fs::write(root.join("src/removed.rs"), "pub struct Removed;\n")?;
    let added = root.join("src/added.rs");
    if added.exists() {
        fs::remove_file(added)?;
    }
    fs::write(root.join("README.md"), README_A)?;
    Ok(())
}

fn write_tree_b(root: &Path) -> TestResult {
    fs::write(root.join("src/lib.rs"), SOURCE_B)?;
    fs::remove_file(root.join("src/removed.rs"))?;
    fs::write(root.join("src/added.rs"), "pub struct Added;\n")?;
    fs::write(root.join("README.md"), README_B)?;
    Ok(())
}

fn build(root: &Path) -> TestResult<ReadService> {
    Ok(ReadService::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
        HistoryConfiguration::default(),
    )?)
}

fn updated(previous: &ReadService, root: &Path) -> TestResult<ReadService> {
    let observed = capture_changes(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        previous.workspace_index(),
    )?;
    let changes = observed.into_changes();
    if changes.is_empty() {
        return Err("fixture change must replace at least one path".into());
    }
    Ok(previous.rebuilt(&changes)?)
}

fn symbol_facts(root: &Path) -> TestResult<BTreeSet<SymbolFqdn>> {
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )?;
    let mut ids = BTreeSet::new();
    for file in index.files() {
        for symbol in file.syntax().symbols() {
            let matched = rift_index::SymbolMatch {
                file,
                symbol,
                rank: rift_ranking::IdentifierMatchClass::QualifiedExact.into(),
            };
            if let Some(identity) = index.assembled_symbol(matched)?.identity() {
                ids.insert(identity.clone());
            }
        }
    }
    Ok(ids)
}

fn case_source_paths(root: &Path) -> TestResult<BTreeSet<String>> {
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )?;
    Ok(index
        .files()
        .map(|file| file.path().as_str().to_owned())
        .filter(|path| matches!(path.as_str(), "src/Case.rs" | "src/case.rs"))
        .collect())
}

fn edge_rows(service: &ReadService, ids: &BTreeSet<SymbolFqdn>) -> TestResult<BTreeSet<EdgeRow>> {
    let edges = service.edges();
    if !edges.is_complete() || edges.dropped_edges() != 0 {
        return Err(format!(
            "edge store incomplete: dropped_edges={}",
            edges.dropped_edges()
        )
        .into());
    }
    let mut rows = BTreeSet::new();
    for id in ids {
        for edge in edges.outgoing(id).iter().chain(edges.incoming(id)) {
            let occurrence = edge.occurrence();
            let range = occurrence.range();
            rows.insert((
                edge.from().as_str().to_owned(),
                edge.to().as_str().to_owned(),
                serde_json::to_string(&edge.kind())?,
                occurrence.unit().to_string(),
                range.start(),
                range.end(),
            ));
        }
    }
    Ok(rows)
}

/// Every candidate read of `fqdns`, serialized, or the refusal slug of one the service
/// does not answer.
fn symbol_rows(service: &ReadService, fqdns: &BTreeSet<SymbolFqdn>) -> TestResult<Vec<String>> {
    let context = service.local_context()?;
    fqdns
        .iter()
        .map(|fqdn| {
            let address = match SymbolAddress::new(&fqdn.language(), &fqdn.path()) {
                Ok(address) => address,
                Err(error) => return Ok(error.slug().to_string()),
            };
            let request = SymbolCandidatesParams {
                fqdn: address,
                revision: None,
                source: None,
                binding: None,
                include: BTreeSet::default(),
                page: 1,
                max_results: MAX_RESULTS_DEFAULT,
            };
            Ok(match service.symbol_candidates(&request, &context) {
                Ok(result) => serde_json::to_string(&result)?,
                Err(error) => error.slug().to_string(),
            })
        })
        .collect()
}

fn assert_matches_cold(
    incremental: &ReadService,
    root: &Path,
    symbol_fqdns: &BTreeSet<SymbolFqdn>,
) -> TestResult {
    let cold = build(root)?;
    assert_eq!(
        incremental.workspace_index().held_bytes(),
        cold.workspace_index().held_bytes(),
        "incremental file bytes must equal a cold build"
    );
    let mut incremental_map: WorkspaceMap = incremental.workspace_map();
    let cold_map = cold.workspace_map();
    incremental_map.revision = cold_map.revision.clone();
    assert_eq!(
        incremental_map, cold_map,
        "incremental map must equal a cold build"
    );
    assert_eq!(
        incremental.index_documents(),
        cold.index_documents(),
        "incremental derived rows must equal a cold build"
    );
    assert_eq!(
        symbol_rows(incremental, symbol_fqdns)?,
        symbol_rows(&cold, symbol_fqdns)?,
        "every symbol candidate read must equal a cold build"
    );
    let incremental_documentation = incremental.documentation_snapshot();
    let cold_documentation = cold.documentation_snapshot();
    assert!(
        !incremental_documentation.index().references.is_empty(),
        "fixture must publish documentation references"
    );
    assert_eq!(
        serde_json::to_value(incremental_documentation.index())?,
        serde_json::to_value(cold_documentation.index())?,
        "incremental documentation blocks, links, and references must equal a cold build"
    );
    assert_eq!(
        edge_rows(incremental, symbol_fqdns)?,
        edge_rows(&cold, symbol_fqdns)?,
        "incremental semantic edges must equal a cold build"
    );
    Ok(())
}

#[test]
fn an_incremental_read_service_matches_cold_workspace_facts() -> TestResult {
    let directory = TempDir::new()?;
    let root = directory.path();
    write_tree_a(root)?;
    let mut symbol_fqdns = symbol_facts(root)?;
    let mut service = build(root)?;
    assert_matches_cold(&service, root, &symbol_fqdns)?;

    write_tree_b(root)?;
    symbol_fqdns.extend(symbol_facts(root)?);
    service = updated(&service, root)?;
    assert_matches_cold(&service, root, &symbol_fqdns)?;

    write_tree_a(root)?;
    service = updated(&service, root)?;
    assert_matches_cold(&service, root, &symbol_fqdns)
}

#[test]
fn case_distinct_read_service_matches_cold_workspace_facts() -> TestResult {
    let directory = TempDir::new()?;
    let root = directory.path();
    write_tree_a(root)?;
    let mut symbol_fqdns = symbol_facts(root)?;
    let mut service = build(root)?;
    assert_matches_cold(&service, root, &symbol_fqdns)?;

    let source_directory = root.join("src");
    let upper = source_directory.join("Case.rs");
    let lower = source_directory.join("case.rs");
    fs::write(&upper, "pub struct UpperBeacon;\n")?;
    let upper_paths = case_source_paths(root)?;
    assert_eq!(
        upper_paths,
        BTreeSet::from(["src/Case.rs".to_owned()]),
        "upper-case fixture path is visible"
    );
    symbol_fqdns.extend(symbol_facts(root)?);
    service = updated(&service, root)?;
    assert_matches_cold(&service, root, &symbol_fqdns)?;

    fs::write(&lower, "pub struct LowerBeacon;\n")?;
    let paths = case_source_paths(root)?;
    let both_paths_coexist = paths.contains("src/Case.rs") && paths.contains("src/case.rs");
    assert_eq!(
        paths.len(),
        if both_paths_coexist { 2 } else { 1 },
        "fixture must expose one path per filesystem entry"
    );
    eprintln!("case-distinct fixture retains both paths: {both_paths_coexist}");
    symbol_fqdns.extend(symbol_facts(root)?);
    service = updated(&service, root)?;
    assert_matches_cold(&service, root, &symbol_fqdns)?;

    fs::write(&lower, "pub struct EditedBeacon;\n")?;
    assert_eq!(
        case_source_paths(root)?,
        paths,
        "editing the lower-case spelling preserves observed path entries"
    );
    symbol_fqdns.extend(symbol_facts(root)?);
    service = updated(&service, root)?;
    assert_matches_cold(&service, root, &symbol_fqdns)?;

    fs::remove_file(&lower)?;
    let remaining_paths = case_source_paths(root)?;
    assert_eq!(
        remaining_paths,
        if both_paths_coexist {
            BTreeSet::from(["src/Case.rs".to_owned()])
        } else {
            BTreeSet::new()
        },
        "removal follows the path entries observed on this filesystem"
    );
    symbol_fqdns.extend(symbol_facts(root)?);
    service = updated(&service, root)?;
    assert_matches_cold(&service, root, &symbol_fqdns)
}

/// Ordered complete stored values; row ids are checked through FTS integrity instead.
const STORED_FACT_QUERIES: &[&str] = &[
    "SELECT identity, path, kind, digest, byte_length, byte_offset, name, qualified_name, \
     identifier_terms, signature, documentation, file_content FROM lexical_documents ORDER BY identity",
    "SELECT path FROM lexical_files ORDER BY path",
    "SELECT identity, digest, payload FROM documentation_sources ORDER BY identity",
    "SELECT identity, source, target, block FROM documentation_references ORDER BY identity",
    "SELECT id, payload FROM documentation_manifest ORDER BY id",
    "SELECT corpus_revision, derivation_revision FROM lexical_index_state ORDER BY id",
    "SELECT term, col, doc, cnt FROM lexical_documents_vocabulary ORDER BY term, col",
];

/// Positions in [`STORED_FACT_QUERIES`] whose rows record file identity keys.
const KEYED_FACT_QUERIES: [usize; 2] = [2, 4];

type StoredFacts = Vec<Vec<Vec<rusqlite::types::Value>>>;

fn stored_facts(path: &Path) -> TestResult<StoredFacts> {
    let connection = rusqlite::Connection::open(path)?;
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    assert_eq!(integrity, "ok");
    for index in ["lexical_documents_fts", "lexical_documents_trigram"] {
        connection.execute(
            &format!("INSERT INTO {index}({index}, rank) VALUES('integrity-check', 1)"),
            [],
        )?;
    }
    let pending: i64 =
        connection.query_row("SELECT count(*) FROM lexical_trigram_pending", [], |row| {
            row.get(0)
        })?;
    assert_eq!(pending, 0, "complete store has no pending trigram rows");
    STORED_FACT_QUERIES
        .iter()
        .map(|query| {
            let mut statement = connection.prepare(query)?;
            let columns = statement.column_count();
            let rows = statement.query_map([], |row| {
                (0..columns)
                    .map(|column| row.get(column))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .collect()
}

/// Reopens the actual store and applies only differences derived by the read service.
async fn persist_service(service: &ReadService, database_path: &Path) -> TestResult {
    const DERIVATION: &str = "local-index-oracle";
    let database = WorkspaceDatabase::open(
        database_path,
        DatabaseName::Index,
        DatabasePool::new(2, 1_000),
    )
    .await?;
    let store = LexicalSearchIndex::attached(
        std::sync::Arc::clone(&database),
        LexicalIndexLimits::default(),
    );
    let recorded = store.recorded_files(DERIVATION).await?.unwrap_or_default();
    let content = service.content_digests();
    let changes = PathChanges::between(&recorded, &content);
    let change = service.lexical_change(&changes);
    let stamp = LexicalStamp::published(service.tree_revision(), DERIVATION);
    let documentation = service.documentation_snapshot();
    store
        .apply_with_documentation(&change, &stamp, &documentation)
        .await?;
    assert_eq!(store.recorded_files(DERIVATION).await?, Some(content));
    let mut completed = false;
    for _ in 0..4 {
        if store.index_trigrams().await?.pending() == 0 {
            completed = true;
            break;
        }
    }
    assert!(completed, "fixture trigram batches must complete");
    database
        .shutdown(tokio::time::Instant::now() + std::time::Duration::from_secs(5))
        .await?;
    Ok(())
}

async fn assert_persisted_matches_cold(
    service: &ReadService,
    root: &Path,
    path: &Path,
) -> TestResult {
    persist_service(service, path).await?;
    let cold_directory = TempDir::new()?;
    let cold_path = cold_directory.path().join("db");
    let cold = build(root)?;
    persist_service(&cold, &cold_path).await?;
    assert_eq!(
        stored_facts(path)?,
        stored_facts(&cold_path)?,
        "complete persisted rows and FTS terms equal a cold build"
    );
    Ok(())
}

#[tokio::test]
async fn persisted_incremental_facts_match_cold_after_restart_and_restore() -> TestResult {
    let directory = TempDir::new()?;
    let store_directory = TempDir::new()?;
    let root = directory.path();
    let database_path = store_directory.path().join("db");
    write_tree_a(root)?;
    let mut service = build(root)?;
    assert_persisted_matches_cold(&service, root, &database_path).await?;
    let initial = stored_facts(&database_path)?;
    let maximum_id = |path: &Path| -> TestResult<i64> {
        Ok(rusqlite::Connection::open(path)?.query_row(
            "SELECT coalesce(max(id), 0) FROM lexical_documents",
            [],
            |row| row.get(0),
        )?)
    };
    let initial_maximum = maximum_id(&database_path)?;
    persist_service(&service, &database_path).await?;
    assert_eq!(
        maximum_id(&database_path)?,
        initial_maximum,
        "unchanged restart rewrites no lexical row"
    );
    assert_eq!(stored_facts(&database_path)?, initial);

    write_tree_b(root)?;
    service = updated(&service, root)?;
    assert_persisted_matches_cold(&service, root, &database_path).await?;
    write_tree_a(root)?;
    service = updated(&service, root)?;
    assert_persisted_matches_cold(&service, root, &database_path).await?;
    // The unversioned tree keys each file by its stat record, and the rewrite moved
    // every stat: the restored tree is another tree state with the first one's bytes.
    // Its documentation sources and manifest record the new keys, as the cold build
    // above does; every other stored fact returns.
    let keyless = |facts: StoredFacts| {
        facts
            .into_iter()
            .enumerate()
            .filter(|(query, _)| !KEYED_FACT_QUERIES.contains(query))
            .map(|(_, rows)| rows)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        keyless(stored_facts(&database_path)?),
        keyless(initial),
        "restored source restores all stored facts"
    );
    Ok(())
}
