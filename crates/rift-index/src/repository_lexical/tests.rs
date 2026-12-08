use super::*;
use crate::WorkspaceContentCache;
use crate::lexical::LexicalDocumentRecord;
use crate::repository_generation::{
    GenerationChange, GenerationFile, PublishResult, RepositoryView,
};
use rift_core::ProjectPath;
use rift_history::fixture::init;
use rift_protocol::identity::SymbolNamespace;
use rift_ranking::{BodyTerms, FieldSet, ParsedQuery, QueryPhase, SearchableField};
use std::fmt::Write as _;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn document(path: &str, text: &str, doc: &str) -> LexicalDocumentRecord {
    LexicalDocumentRecord {
        identity: format!("file/{path}"),
        path: path.to_owned(),
        kind: "text_file".into(),
        digest: "digest".into(),
        byte_length: i64::try_from(text.len()).expect("fixture byte length"),
        byte_offset: Some(0),
        name: Some(path.into()),
        qualified_name: None,
        identifier_terms: None,
        signature: None,
        documentation: Some(doc.into()),
        file_content: Some(text.into()),
    }
}

fn lexical_projection<'a>(
    path: &'a ProjectPath,
    source: &'a str,
    bytes: &'a [u8],
) -> GenerationChange<'a> {
    GenerationChange {
        path,
        file: Some(GenerationFile {
            source,
            source_digest: rift_core::FileDigest::of(source.as_bytes()),
            executable: false,
            lexical: Some(bytes),
            lexical_context: None,
            semantic: None,
        }),
    }
}

/// Publishes `changes` on `head` with staged lexical rows, refusing a conflict.
fn staged(
    view: &RepositoryView,
    head: Option<i64>,
    revision: &str,
    changes: &[GenerationChange<'_>],
) -> Result<crate::repository_generation::GenerationHead, Box<dyn std::error::Error>> {
    match view.publish_with(head, head, revision, None, changes, mark_ready)? {
        PublishResult::Published(published) => Ok(published),
        PublishResult::Conflict => Err(format!("{revision} conflicted").into()),
    }
}

fn native(
    records: &[&LexicalDocumentRecord],
    query: &ParsedQuery,
    phase: QueryPhase,
    path: Option<&ProjectPath>,
    limit: u32,
) -> rusqlite::Result<Vec<(String, f64, FieldSet)>> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE VIRTUAL TABLE f USING fts5(name,qualified_name,identifier_terms,signature,documentation,file_content,tokenize='unicode61 remove_diacritics 0'); CREATE TABLE m(id INTEGER PRIMARY KEY, identity TEXT, path TEXT);")?;
    for rec in records {
        db.execute(
            "INSERT INTO f VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                rec.name,
                rec.qualified_name,
                rec.identifier_terms,
                rec.signature,
                rec.documentation,
                rec.file_content
            ],
        )?;
        db.execute(
            "INSERT INTO m VALUES(?1,?2,?3)",
            params![db.last_insert_rowid(), rec.identity, rec.path],
        )?;
    }
    let mut sql = String::from("SELECT m.identity,bm25(f,10,6,4,2,1.5,1) rank");
    for index in 0..6 {
        let weights = (0..6)
            .map(|col| if col == index { "1" } else { "0" })
            .collect::<Vec<_>>()
            .join(",");
        let _ = write!(sql, ",bm25(f,{weights})");
    }
    sql.push_str(" FROM f JOIN m ON m.id=f.rowid WHERE f MATCH ?1 AND (?2 IS NULL OR path=?2) ORDER BY rank,identity LIMIT ?3");
    let mut stmt = db.prepare(&sql)?;
    stmt.query_map(
        params![query.render(phase), path.map(ProjectPath::as_str), limit],
        |r| {
            let mut fields = FieldSet::EMPTY;
            for (i, f) in SearchableField::ALL.into_iter().enumerate() {
                if r.get::<_, f64>(2 + i)? != 0.0 {
                    fields = fields.with(f);
                }
            }
            Ok((r.get(0)?, r.get(1)?, fields))
        },
    )?
    .collect()
}

fn assert_matches_native(
    view: &RepositoryView,
    generation: i64,
    items: &[&LexicalDocumentRecord],
    paths: &[ProjectPath],
) -> TestResult {
    for text in [
        "alpha",
        "gamma",
        "a",
        "\"a a\"",
        "alp gam",
        "\"gamma alpha\" alp bet",
        "\"café\" 界",
        "\"---\" alpha",
        "alpha \"alpha\"",
        "alpha gamma \"gamma alpha\" beta",
    ] {
        let query = ParsedQuery::parse(text)?;
        for phase in [QueryPhase::Precise, QueryPhase::Broad] {
            for (path, limit) in [
                (None, 10),
                (None, 1),
                (Some(&paths[0]), 1),
                (Some(&paths[1]), 0),
            ] {
                let expected = native(items, &query, phase, path, limit + 1)?;
                let ranking = view.search_lexical(generation, &query, phase, path, limit)?;
                assert_eq!(
                    ranking.truncated_at(),
                    (expected.len() > limit as usize).then_some(limit),
                    "{text}"
                );
                let actual = ranking
                    .matches()
                    .iter()
                    .map(|m| (m.identity().as_str().to_owned(), m.rank(), m.fields()))
                    .collect::<Vec<_>>();
                let expected = expected
                    .into_iter()
                    .take(limit as usize)
                    .collect::<Vec<_>>();
                assert_eq!(
                    actual, expected,
                    "generation {generation} {phase:?} {text} path {path:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn selected_generation_matches_native_fts5_scores_fields_limits_and_frequencies() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let cache = WorkspaceContentCache::default().for_workspace(tmp.path())?;
    let view = cache
        .repository_view(&SymbolNamespace::Local, "lexical")?
        .expect("Git view");
    let original = [
        document("a.ts", "alpha alphabet a a a gamma café 界", "gamma alpha"),
        document("b.ts", "gamma gamma alpha alpha", "alpha"),
        document("c.ts", "café alpha gamma alphabet", "gamma alpha"),
        document("d.ts", "unrelated", "unrelated"),
        document("e.ts", "another", "a a"),
    ];
    let paths = original
        .iter()
        .map(|r| ProjectPath::new(r.path.clone()))
        .collect::<Result<Vec<_>, _>>()?;
    let encoded = original
        .iter()
        .map(|r| serde_json::to_vec(&[r]))
        .collect::<Result<Vec<_>, _>>()?;
    let changes = paths
        .iter()
        .zip(&encoded)
        .map(|(path, bytes)| lexical_projection(path, "source", bytes))
        .collect::<Vec<_>>();
    let base = staged(&view, None, "base", &changes)?;
    let edited = document("b.ts", "new beta beta", "alpha");
    let replacement = serde_json::to_vec(&[&edited])?;
    let delta = [
        lexical_projection(&paths[1], "changed", &replacement),
        GenerationChange {
            path: &paths[2],
            file: None,
        },
    ];
    let after = staged(&view, Some(base.id), "edit", &delta)?;
    for (generation, items) in [
        (base.id, original.iter().collect::<Vec<_>>()),
        (
            after.id,
            vec![&original[0], &edited, &original[3], &original[4]],
        ),
    ] {
        assert_matches_native(&view, generation, &items, &paths)?;
    }
    let invalid = ParsedQuery::parse("\"alpha\0gamma\"")?;
    assert!(
        view.search_lexical(after.id, &invalid, QueryPhase::Precise, None, 1)
            .is_err()
    );
    let terms = BodyTerms::of(&ParsedQuery::parse("alpha gamma beta")?);
    let freq = view.lexical_frequencies(after.id, &terms)?;
    assert_eq!(
        (
            freq.rows(),
            freq.rows_holding("alpha"),
            freq.rows_holding("gamma"),
            freq.rows_holding("beta")
        ),
        (4, 1, 1, 1)
    );
    // A republished projection adds membership only. A corrupt replacement rolls back its head.
    let reused = staged(&view, Some(after.id), "reuse", &changes[..1])?;
    let projection_count = view.read("test count", |db| {
        db.query_row("SELECT count(*) FROM repo_lexical_projections", [], |r| {
            r.get::<_, i64>(0)
        })
    })?;
    // A republished path writes its own projection row.
    assert_eq!(projection_count, 7);
    assert!(
        view.publish_with(
            Some(reused.id),
            Some(reused.id),
            "broken",
            None,
            &[lexical_projection(&paths[0], "invalid", b"?")],
            mark_ready
        )
        .is_err()
    );
    assert_eq!(view.head()?.expect("head").id, reused.id);
    Ok(())
}

#[test]
fn trigram_ranges_and_empty_projections_follow_membership_and_compaction() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "trigram")?
        .expect("repository");
    let a = ProjectPath::new("a.ts")?;
    let b = ProjectPath::new("b.ts")?;
    let e = ProjectPath::new("empty.ts")?;
    let f = ProjectPath::new("empty2.ts")?;
    let first = document(a.as_str(), "one\n", "metadata");
    let mut second = document(a.as_str(), "two\n", "metadata");
    second.identity.push_str("/1");
    second.byte_offset = Some(4);
    let b_doc = document(b.as_str(), "one two", "metadata");
    let a_bytes = serde_json::to_vec(&[first, second])?;
    let b_bytes = serde_json::to_vec(&[b_doc])?;
    let projections = [
        (&a, a_bytes.as_slice()),
        (&b, b_bytes.as_slice()),
        (&e, b"[]"),
        (&f, b"[]"),
    ];
    let changes = projections
        .into_iter()
        .map(|(path, bytes)| lexical_projection(path, "source", bytes))
        .collect::<Vec<_>>();
    let base = staged(&view, None, "base", &changes)?;
    let all = rift_ranking::Prefilter::All(
        ["one", "two"]
            .into_iter()
            .map(|s| {
                rift_ranking::Prefilter::Literal(std::collections::BTreeSet::from([s.to_owned()]))
            })
            .collect(),
    );
    let same_row = view.pattern_candidates(base.id, &all, true, 1)?;
    let candidates = same_row.candidates();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].path(), &b);
    assert_eq!(candidates[0].spans(), std::slice::from_ref(&(0..7)));
    assert_eq!(
        view.pattern_candidates(base.id, &all, false, 3)?
            .truncated_at(),
        Some(3)
    );
    let cross = view.pattern_candidates(base.id, &all, false, 4)?;
    assert_eq!(
        cross
            .candidates()
            .iter()
            .map(crate::trigram_store::PatternCandidate::path)
            .collect::<Vec<_>>(),
        [&a, &b]
    );
    assert!(
        cross
            .candidates()
            .iter()
            .all(|file| file.spans().is_empty())
    );
    let edit = [GenerationChange {
        path: &b,
        file: None,
    }];
    let head = staged(&view, Some(base.id), "edit", &edit)?;
    assert!(
        view.pattern_candidates(head.id, &all, true, 0)?
            .candidates()
            .is_empty()
    );
    let cross = view.pattern_candidates(head.id, &all, false, 2)?;
    assert_eq!(cross.candidates()[0].path(), &a);
    let wrong = [lexical_projection(&b, "bad", &a_bytes)];
    assert!(
        view.publish_with(
            Some(head.id),
            Some(head.id),
            "bad path",
            None,
            &wrong,
            mark_ready
        )
        .is_err()
    );
    WorkspaceContentCache::compact_repository(tmp.path())?;
    let counts=view.read("count surviving rows",|db|{
        db.query_row("SELECT (SELECT count(*) FROM repo_lexical_projections),(SELECT count(*) FROM repo_lexical_documents),(SELECT count(*) FROM repo_lexical_fts),(SELECT count(*) FROM repo_lexical_trigram)",[],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,i64>(2)?,row.get::<_,i64>(3)?)))
    })?;
    // Each live path keeps its own projection, an empty one included.
    assert_eq!(counts, (3, 2, 2, 2));
    assert_eq!(view.pattern_candidates(head.id, &all, false, 2)?, cross);
    Ok(())
}

#[test]
fn request_snapshot_keeps_words_frequencies_and_trigrams_through_compaction() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "words")?
        .expect("Git view");
    let path = ProjectPath::new("one.ts")?;
    let publish = |expected: Option<i64>, text: &str| -> Result<i64, Box<dyn std::error::Error>> {
        let bytes = serde_json::to_vec(&[document(path.as_str(), text, "")])?;
        let changes = [GenerationChange {
            path: &path,
            file: Some(GenerationFile {
                source: text,
                source_digest: rift_core::FileDigest::of(text.as_bytes()),
                executable: false,
                lexical: Some(&bytes),
                lexical_context: None,
                semantic: None,
            }),
        }];
        let PublishResult::Published(head) =
            view.publish_with(expected, expected, text, None, &changes, mark_ready)?
        else {
            return Err("unexpected conflict".into());
        };
        Ok(head.id)
    };
    let before = publish(None, "before")?;
    let first = view.pin_revision("before")?.ok_or("expected revision")?;
    assert_eq!(first.generation(), before);
    assert!(first.read("check snapshot permissions", |db| {
        db.is_readonly(rusqlite::MAIN_DB)
    })?);
    let pinned = first.clone();
    drop(first);
    let after = publish(Some(before), "after")?;
    assert!(view.pin_revision("before")?.is_none());
    let current = view.pin_revision("after")?.ok_or("expected new revision")?;
    assert_eq!(current.generation(), after);
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    assert!(view.inventory(before, 1).is_err());
    let query = ParsedQuery::parse("before")?;
    let terms = BodyTerms::of(&query);
    let filter =
        rift_ranking::Prefilter::Literal(std::collections::BTreeSet::from(["bef".to_owned()]));
    for (snapshot, matches) in [(&pinned, 1), (&current, 0)] {
        let hits = snapshot.search_lexical(&query, QueryPhase::Precise, None, 1)?;
        assert_eq!(hits.matches().len(), matches);
        assert_eq!(
            snapshot.lexical_frequencies(&terms)?.rows_holding("before"),
            u64::try_from(matches)?
        );
        assert_eq!(
            snapshot
                .pattern_candidates(&filter, true, 1)?
                .candidates()
                .len(),
            matches
        );
    }
    drop(pinned);
    drop(current);
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    let database =
        WorkspaceContentCache::repository_database_path(tmp.path())?.expect("Git database");
    let connection = Connection::open(database)?;
    let checkpoint = connection.query_row("PRAGMA wal_checkpoint(NOOP)", [], |row| {
        Ok((row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))
    })?;
    assert_eq!(checkpoint, (0, 0));
    Ok(())
}

#[test]
fn each_generation_keeps_its_exact_document_range_through_compaction() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "shared rows")?
        .expect("Git view");
    let path = ProjectPath::new("one.ts")?;
    let content = "unchanged searchable text";
    let publish = |expected, revision, offset| -> Result<i64, Box<dyn std::error::Error>> {
        let mut record = document(path.as_str(), content, "");
        record.byte_offset = Some(offset);
        let bytes = serde_json::to_vec(&[record])?;
        let changes = [GenerationChange {
            path: &path,
            file: Some(GenerationFile {
                source: revision,
                source_digest: rift_core::FileDigest::of(revision.as_bytes()),
                executable: false,
                lexical: Some(&bytes),
                lexical_context: None,
                semantic: None,
            }),
        }];
        let PublishResult::Published(head) =
            view.publish_with(expected, expected, revision, None, &changes, mark_ready)?
        else {
            return Err("unexpected conflict".into());
        };
        Ok(head.id)
    };
    let before = publish(None, "before", 0)?;
    let pinned = view.pin_generation(before)?;
    let after = publish(Some(before), "after", 4)?;
    let current = view.pin_generation(after)?;
    let counts = || {
        view.read("count document postings", |db| {
            db.query_row(
                "SELECT (SELECT count(*) FROM repo_lexical_documents),
                        (SELECT count(*) FROM repo_lexical_fts),
                        (SELECT count(*) FROM repo_lexical_trigram)",
                [],
                |row| {
                    Ok((
                        row.get::<_, u32>(0)?,
                        row.get::<_, u32>(1)?,
                        row.get::<_, u32>(2)?,
                    ))
                },
            )
        })
    };
    // Each generation's projection owns its document and postings until compaction folds
    // the earlier generation.
    assert_eq!(counts()?, (2, 2, 2));
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    assert_eq!(counts()?, (1, 1, 1));
    let query = ParsedQuery::parse("searchable")?;
    let terms = BodyTerms::of(&query);
    let filter =
        rift_ranking::Prefilter::Literal(std::collections::BTreeSet::from(["sea".to_owned()]));
    for (snapshot, start) in [(&pinned, 0), (&current, 4)] {
        let range = start..start + u64::try_from(content.len())?;
        let hits = snapshot.search_lexical(&query, QueryPhase::Precise, None, 1)?;
        assert_eq!(hits.matches().len(), 1);
        assert_eq!(hits.matches()[0].file_range(), Some(&range));
        assert_eq!(
            snapshot
                .lexical_frequencies(&terms)?
                .rows_holding("searchable"),
            1
        );
        let rows = snapshot.pattern_candidates(&filter, true, 1)?;
        assert_eq!(rows.candidates()[0].spans(), &[range]);
    }
    Ok(())
}

#[test]
fn a_generation_past_units_max_is_refused_and_a_removal_frees_its_units() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "p")?
        .ok_or("missing repository")?
        .with_units_max(1);
    let a = ProjectPath::new("a.txt")?;
    let b = ProjectPath::new("b.txt")?;
    let one = |path: &ProjectPath, text: &str| {
        serde_json::to_vec(&[document(path.as_str(), text, "doc")])
    };
    let (a_bytes, b_bytes) = (one(&a, "alpha")?, one(&b, "beta")?);
    let PublishResult::Published(base) = view.publish_with(
        None,
        None,
        "base",
        None,
        &[lexical_projection(&a, "alpha", &a_bytes)],
        mark_ready,
    )?
    else {
        panic!("base conflict")
    };
    let refused = view
        .publish_with(
            Some(base.id),
            Some(base.id),
            "over",
            None,
            &[lexical_projection(&b, "beta", &b_bytes)],
            mark_ready,
        )
        .expect_err("a second unit passes the bound");
    assert_eq!(
        refused.slug(),
        rift_error::errors::index::lexical_unit_limit::SLUG
    );
    assert_eq!(view.head()?, Some(base.clone()));
    let replaced = [
        GenerationChange {
            path: &a,
            file: None,
        },
        lexical_projection(&b, "beta", &b_bytes),
    ];
    assert!(matches!(
        view.publish_with(
            Some(base.id),
            Some(base.id),
            "moved",
            None,
            &replaced,
            mark_ready
        )?,
        PublishResult::Published(_)
    ));
    Ok(())
}

fn declaration(path: &str, identity: &str, name: &str, offset: i64) -> LexicalDocumentRecord {
    LexicalDocumentRecord {
        identity: identity.to_owned(),
        path: path.to_owned(),
        kind: "symbol".into(),
        digest: "digest".into(),
        byte_length: 8,
        byte_offset: Some(offset),
        name: Some(name.into()),
        qualified_name: None,
        identifier_terms: None,
        signature: None,
        documentation: None,
        file_content: None,
    }
}

/// Identity, first byte, and newest holding commit of one history answer.
type HistoryRow = (String, u64, String);

fn history(
    read: &crate::repository_generation::RepositoryRead,
    text: &str,
) -> Result<Vec<HistoryRow>, Box<dyn std::error::Error>> {
    Ok(read
        .search_history(&ParsedQuery::parse(text)?, QueryPhase::Broad, None, 10)?
        .iter()
        .map(|hit| {
            (
                hit.lexical().identity().as_str().to_owned(),
                hit.lexical().file_range().map_or(0, |range| range.start),
                hit.commit().to_owned(),
            )
        })
        .collect())
}

/// Encodes symbol rows the way the history fill takes them. History answers symbols
/// alone, so each row carries the facts of its declaration.
fn encode(records: &[LexicalDocumentRecord]) -> serde_json::Result<Vec<u8>> {
    let rows = records
        .iter()
        .map(|record| {
            let start = record
                .byte_offset
                .and_then(|offset| u64::try_from(offset).ok())
                .unwrap_or(0);
            crate::lexical::RepositoryLexicalRecord {
                record: LexicalDocumentRecord {
                    identity: record.identity.clone(),
                    path: record.path.clone(),
                    kind: record.kind.clone(),
                    digest: record.digest.clone(),
                    byte_length: record.byte_length,
                    byte_offset: record.byte_offset,
                    name: record.name.clone(),
                    qualified_name: record.name.clone(),
                    identifier_terms: None,
                    signature: None,
                    documentation: None,
                    file_content: None,
                },
                declaration: Some(crate::lexical::RepositoryDeclaration {
                    language: rift_core::Language {
                        name: "rust".to_owned(),
                        dialect: None,
                    },
                    exact_kind: rift_core::ExactKind("function".to_owned()),
                    start,
                    end: start + 8,
                    line: 1,
                }),
            }
        })
        .collect::<Vec<_>>();
    serde_json::to_vec(&rows)
}

#[test]
fn history_reads_rows_retained_commits_hold_and_the_served_tree_does_not() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "history")?
        .expect("repository");
    let (a, b) = (ProjectPath::new("a.rs")?, ProjectPath::new("b.rs")?);
    let a1 = encode(&[
        declaration("a.rs", "sym/a/beacon", "signal older", 0),
        declaration("a.rs", "sym/a/kept", "steady before", 10),
    ])?;
    let a2 = encode(&[
        declaration("a.rs", "sym/a/beacon", "signal newer", 20),
        declaration("a.rs", "sym/a/kept", "steady before", 10),
    ])?;
    let a3 = encode(&[declaration("a.rs", "sym/a/kept", "steady", 10)])?;
    let b1 = encode(&[declaration("b.rs", "sym/b/retired", "retired", 0)])?;
    // Retained commits publish source alone. The history fill gives the versions the
    // served tree does not hold their rows; the served version keeps current rows.
    let source = |path, text| GenerationChange {
        path,
        file: Some(GenerationFile::source(
            text,
            rift_core::FileDigest::of(text.as_bytes()),
            false,
        )),
    };
    let c1 = view.publish_commit("c1", None, &[source(&a, "a1"), source(&b, "b1 text")])?;
    let c2 = view.publish_commit("c2", Some(c1.id), &[source(&a, "a2")])?;
    let c3 = view.publish_commit(
        "c3",
        Some(c2.id),
        &[
            lexical_projection(&a, "a3", &a3),
            GenerationChange {
                path: &b,
                file: None,
            },
        ],
    )?;
    let rows = |entries: &[(&ProjectPath, &Vec<u8>)]| {
        entries
            .iter()
            .map(|(path, bytes)| ((*path).clone(), (*bytes).clone()))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    assert_eq!(view.fill_history(c1.id, &rows(&[(&a, &a1), (&b, &b1)]))?, 2);
    assert_eq!(view.fill_history(c2.id, &rows(&[(&a, &a2)]))?, 1);
    // A version that holds its rows takes none again.
    assert_eq!(view.fill_history(c2.id, &rows(&[(&a, &a2)]))?, 0);
    let served = match view.publish_with(None, Some(c3.id), "work", None, &[], mark_ready)? {
        PublishResult::Published(head) => head,
        PublishResult::Conflict => return Err("work conflicted".into()),
    };
    let read = view.pin_generation(served.id)?;

    // A removed declaration names the newest commit whose tree still held it.
    assert_eq!(
        history(&read, "retired")?,
        [("sym/b/retired".to_owned(), 0, "c2".to_owned())]
    );
    // One identity answers once, with the row of the newest generation that published it.
    assert_eq!(
        history(&read, "signal")?,
        [("sym/a/beacon".to_owned(), 20, "c2".to_owned())]
    );
    // An identity the served tree holds stays out, even through words only older rows carry.
    assert!(history(&read, "steady")?.is_empty());
    assert!(history(&read, "before")?.is_empty());
    // The declaration's text reads out of the file version its retained commit published.
    let retired =
        read.search_history(&ParsedQuery::parse("retired")?, QueryPhase::Broad, None, 10)?;
    assert_eq!(retired[0].generation(), c1.id);
    assert_eq!(read.history_text(&retired[0])?.as_deref(), Some("b1 text"));
    // The limit is applied after one row stands for each identity.
    let both = read.search_history(
        &ParsedQuery::parse("signal retired")?,
        QueryPhase::Broad,
        None,
        1,
    )?;
    assert_eq!(both.len(), 1);
    // A second snapshot of the same generation answers the same rows on its own connection.
    let second = read.second()?.expect("the store holds the generation");
    assert_eq!(history(&second, "retired")?, history(&read, "retired")?);
    // The served tree's own answer is unchanged.
    let current =
        read.search_lexical(&ParsedQuery::parse("steady")?, QueryPhase::Broad, None, 10)?;
    assert_eq!(current.matches().len(), 1);
    Ok(())
}
