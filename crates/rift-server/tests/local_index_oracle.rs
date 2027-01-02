//! Compare incremental and cold read-service facts after file replacement and restore.
//!
//! Keep complete file keys, index documents, documentation metadata, and edge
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
use rift_protocol::identity::SymbolAddress;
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

fn symbol_facts(root: &Path) -> TestResult<BTreeSet<SymbolAddress>> {
    let index = WorkspaceIndex::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::default(),
    )?;
    index_symbols(&index)
}

fn index_symbols(index: &WorkspaceIndex) -> TestResult<BTreeSet<SymbolAddress>> {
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

fn edge_rows(
    service: &ReadService,
    ids: &BTreeSet<SymbolAddress>,
) -> TestResult<BTreeSet<EdgeRow>> {
    let edges = service.edges()?;
    let mut rows = BTreeSet::new();
    for id in ids {
        for edge in edges.outgoing(id).into_iter().chain(edges.incoming(id)) {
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
fn symbol_rows(service: &ReadService, fqdns: &BTreeSet<SymbolAddress>) -> TestResult<Vec<String>> {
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
    symbol_fqdns: &BTreeSet<SymbolAddress>,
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
    "SELECT identity, path, kind, byte_length, byte_offset, name, qualified_name, \
     identifier_terms, signature, documentation, file_content FROM lexical_documents ORDER BY identity",
    "SELECT path, lexical_context FROM lexical_files ORDER BY path",
    "SELECT identity, input_key, payload FROM documentation_sources ORDER BY identity",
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
    let content = service.lexical_sources();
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

fn check_graph(index: &WorkspaceIndex, cold: &WorkspaceIndex) {
    let records = |tree: &WorkspaceIndex| {
        let mut rows = tree
            .graph_layers()
            .flat_map(|layer| {
                layer.records().map(move |position| {
                    // Publication revisions are local to a build. Compare the resolution,
                    // address and all member bindings and facts in contribution order.
                    let graph = layer.graph();
                    let state = graph.record_state(position).expect("record");
                    let members = graph.record_member_facts(position).collect::<Vec<_>>();
                    format!("{state:?} {members:?}")
                })
            })
            .collect::<Vec<_>>();
        rows.sort();
        rows
    };
    let uses = |tree: &WorkspaceIndex| {
        let mut rows = tree
            .static_uses()
            .map(|row| format!("{row:?}"))
            .collect::<Vec<_>>();
        rows.sort();
        rows
    };
    let expected = cold
        .undeclared_file_modules(|| Ok(()))
        .collect::<Result<std::collections::BTreeSet<_>, _>>()
        .expect("module inventory");
    assert!(
        expected
            .iter()
            .any(|module| module.path().specifier() == "empty")
    );
    let mut named = BTreeSet::new();
    for module in &expected {
        named.extend(index.undeclared_file_modules_named(&module.path().specifier()));
    }
    assert_eq!(named, expected);
    assert_eq!(records(index), records(cold));
    assert_eq!(uses(index), uses(cold));
    assert_eq!(index.usage_counts(), cold.usage_counts());
    assert!(!cold.usage_counts().is_empty());
    for target in cold.usage_counts().keys() {
        let occurrences = |tree: &WorkspaceIndex| {
            tree.static_usage_evidence(target)
                .map(|row| format!("{row:?}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(occurrences(index), occurrences(cold), "{target:?}");
    }
}

fn check_repository(index: &WorkspaceIndex, cold: &WorkspaceIndex) -> TestResult {
    use rift_ranking::{ParsedQuery, QueryPhase};

    let read = |tree: &WorkspaceIndex, policy: &str| -> TestResult<_> {
        let view = tree
            .content_cache()
            .repository_view(tree.namespace(), policy)?
            .ok_or("view")?;
        let generation = tree
            .repository_generation(policy)?
            .ok_or("published revision")?;
        let inventory = view.inventory(generation.generation(), tree.limits().files_max())?;
        let query = ParsedQuery::parse("leaf caller introduced")?;
        let matches = generation.search_lexical(&query, QueryPhase::Broad, None)?;
        assert!(!matches.matches().is_empty());
        Ok((inventory, matches))
    };
    assert_eq!(read(index, "edited")?, read(cold, "cold")?);
    Ok(())
}

fn compare_publication(service: &ReadService, cold: &ReadService) -> TestResult {
    let ids = index_symbols(cold.workspace_index())?;
    assert_eq!(index_symbols(service.workspace_index())?, ids);
    assert_eq!(edge_rows(service, &ids)?, edge_rows(cold, &ids)?);
    check_graph(service.workspace_index(), cold.workspace_index());
    check_repository(service.workspace_index(), cold.workspace_index())
}

fn edit_sources(
    root: &Path,
    names: &mut Vec<String>,
    step: usize,
    random: &mut impl FnMut() -> usize,
    source: impl Fn(usize) -> String,
) -> TestResult {
    let selected = random() % names.len();
    let name = format!("introduced{step}.ts");
    match step {
        20 | 21 => {
            for number in 100..300 {
                let text = source(number);
                let formatted = if step == 21 {
                    text.replace(" return leaf(); ", "\n  return leaf();\n")
                } else {
                    text
                };
                fs::write(root.join(format!("format{number}.ts")), formatted)?;
            }
        }
        _ => match random() % 5 {
            0 if names.len() > 2 => fs::remove_file(root.join(names.swap_remove(selected)))?,
            1 => {
                fs::rename(root.join(&names[selected]), root.join(&name))?;
                names[selected] = name;
            }
            2 => {
                fs::write(root.join(&name), source(step + 10))?;
                names.push(name);
            }
            3 => fs::write(
                root.join("package.json"),
                format!(
                    r#"{{"name":"example","main":"{}","version":"1.0.{step}"}}"#,
                    names[selected]
                ),
            )?,
            _ => fs::write(root.join(&names[selected]), source(step + 40))?,
        },
    }
    Ok(())
}

#[test]
fn randomized_edits_and_formatting_match_cold_before_and_after_compaction() -> TestResult {
    use rift_index::WorkspaceContentCache;
    use rift_index::repository_generation::RepositoryLexicalBounds;

    let directory = TempDir::new()?;
    let root = directory.path();
    rift_history::fixture::init(root);
    let bounds = RepositoryLexicalBounds {
        unit_bytes_max: 16 << 20,
    };
    let visibility = SourceVisibility::default();
    let source = |number: usize| {
        format!(
            "import {{ leaf }} from './target';\nexport function caller{number}() {{ return leaf(); }}\n"
        )
    };
    fs::write(
        root.join("target.ts"),
        "export function leaf() { return 1; }\n",
    )?;
    fs::write(
        root.join("package.json"),
        r#"{"name":"example","main":"target.ts"}"#,
    )?;
    fs::write(root.join("empty.ts"), "// no declarations\n")?;
    let mut names = (0..8)
        .map(|number| format!("file{number}.ts"))
        .collect::<Vec<_>>();
    for (number, name) in names.iter().enumerate() {
        fs::write(root.join(name), source(number))?;
    }
    let mut service = build(root)?;
    assert!(service.publish_repository_generation(
        "edited",
        bounds,
        false,
        None,
        (&visibility, 1),
        &|| false
    )?);
    let mut random = edit_sequence();
    for step in 0..22 {
        edit_sources(root, &mut names, step, &mut random, source)?;
        let changes = capture_changes(
            root,
            WorkspaceIndexLimits::default(),
            &visibility,
            service.workspace_index(),
        )?
        .into_changes();
        assert!(!changes.is_empty());
        let next = service.edited_cancellable(&changes, &|| false)?;
        let paths = changes
            .paths()
            .chain(next.workspace_index().lexical_projection_changes())
            .cloned()
            .collect();
        let publish = || {
            next.publish_repository_generation(
                "edited",
                bounds,
                false,
                Some((service.workspace_revision(), &paths)),
                (&visibility, 1),
                &|| false,
            )
        };
        if matches!(step, 4 | 14) {
            let published =
                rewrite_during_compaction(&service, root, bounds, &visibility, &|| {
                    assert!(publish().expect("edit during compaction"));
                })?;
            assert_eq!(&published, next.workspace_revision());
        } else {
            assert!(publish()?);
        }
        service = next;
        let cold = build(root)?;
        assert!(cold.publish_repository_generation(
            "cold",
            bounds,
            true,
            None,
            (&visibility, 1),
            &|| false
        )?);
        compare_publication(&service, &cold)?;
        if matches!(step, 9 | 19 | 21) {
            assert!(WorkspaceContentCache::compact_repository(root)?);
            let folded = service.workspace_index().folded(&|| false)?;
            let folded = ReadService::from_prepared_index(
                folded,
                service.source_policy_handle(),
                std::sync::Arc::clone(service.dependency_context()),
                HistoryConfiguration::default(),
                service.dependency_configuration().clone(),
            );
            compare_publication(&folded, &cold)?;
        }
    }
    Ok(())
}

fn edit_sequence() -> impl FnMut() -> usize {
    let mut seed = 1448_u32;
    move || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as usize
    }
}

/// Leave an older path outside the rewrite. The next edits put several
/// generations between it and the head before the oracle folds them.
fn rewrite_during_compaction(
    service: &ReadService,
    root: &Path,
    bounds: rift_index::repository_generation::RepositoryLexicalBounds,
    visibility: &SourceVisibility,
    publish: &(dyn Fn() + Sync),
) -> TestResult<rift_index::WorkspaceRevision> {
    use rift_index::repository_generation::{PublicationEdits, PublicationWork, TransactionBounds};
    use std::sync::atomic::{AtomicBool, Ordering};
    struct During<'a>(&'a (dyn Fn() + Sync), AtomicBool);
    impl std::fmt::Debug for During<'_> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("During")
        }
    }
    impl PublicationEdits for During<'_> {
        fn pending(
            &self,
            _: &rift_index::WorkspaceRevision,
            _: Option<&str>,
        ) -> Option<(
            std::sync::Arc<WorkspaceIndex>,
            BTreeSet<rift_core::ProjectPath>,
        )> {
            if !self.1.swap(true, Ordering::SeqCst) {
                (self.0)();
            }
            None
        }
    }
    let written = AtomicBool::new(false);
    let compact = || {
        assert!(
            rift_index::WorkspaceContentCache::compact_repository_with_progress(root, &|step| {
                if matches!(
                    step,
                    rift_protocol::lock::IndexCompactStep::Tables { done: 1, .. }
                ) {
                    publish();
                    written.store(true, Ordering::SeqCst);
                }
            })
            .expect("compact while staged")
        );
    };
    let edits = During(&compact, AtomicBool::new(false));
    let work = PublicationWork {
        transaction: TransactionBounds {
            units_max: 1,
            bytes_max: usize::MAX,
        },
        edits: Some(&edits),
        ..Default::default()
    };
    let paths = ["empty.ts", "target.ts"]
        .into_iter()
        .map(rift_core::ProjectPath::new)
        .collect::<Result<_, _>>()?;
    let published = service
        .publish_repository_generation_on(
            "edited",
            (bounds, work),
            true,
            Some((service.workspace_revision(), &paths)),
            (visibility, 1),
            (&std::sync::Arc::default(), &|| false),
        )?
        .ok_or("missing published revision")?;
    assert!(written.load(Ordering::SeqCst));
    Ok(published)
}
