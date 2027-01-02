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
            source_key: crate::test_capture(source),
            executable: false,
            angular: false,
            lexical: Some(LexicalRows::Encoded(bytes)),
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

/// One table that holds each record whole. It is filled once and asked every query.
struct Native(Connection);

impl Native {
    fn of(records: &[&LexicalDocumentRecord]) -> rusqlite::Result<Self> {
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
        Ok(Self(db))
    }

    /// Up to `limit` records that match `query`, each with its rank and matched columns.
    fn ranked(
        &self,
        query: &ParsedQuery,
        phase: QueryPhase,
        path: Option<&ProjectPath>,
        limit: u32,
    ) -> rusqlite::Result<Vec<(String, f64, FieldSet)>> {
        let mut sql = String::from("SELECT m.identity,bm25(f,10,6,4,2,1.5,1) rank");
        for index in 0..6 {
            let weights = (0..6)
                .map(|col| if col == index { "1" } else { "0" })
                .collect::<Vec<_>>()
                .join(",");
            let _ = write!(sql, ",bm25(f,{weights})");
        }
        sql.push_str(" FROM f JOIN m ON m.id=f.rowid WHERE f MATCH ?1 AND (?2 IS NULL OR path=?2) ORDER BY rank,identity LIMIT ?3");
        let mut stmt = self.0.prepare(&sql)?;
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
}

fn assert_matches_native(
    view: &RepositoryView,
    generation: i64,
    items: &[&LexicalDocumentRecord],
    paths: &[ProjectPath],
) -> TestResult {
    let native = Native::of(items)?;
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
            for path in [None, Some(&paths[0]), Some(&paths[1])] {
                let expected = native.ranked(&query, phase, path, u32::MAX)?;
                let ranking = view.search_lexical(generation, &query, phase, path)?;
                let actual = ranking
                    .matches()
                    .iter()
                    .map(|m| (m.identity().as_str().to_owned(), m.rank(), m.fields()))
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
        view.search_lexical(after.id, &invalid, QueryPhase::Precise, None)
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
    let same_row = view.pattern_candidates(base.id, &all, true)?;
    let candidates = same_row.candidates();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].path(), &b);
    assert_eq!(candidates[0].spans(), std::slice::from_ref(&(0..7)));
    let cross = view.pattern_candidates(base.id, &all, false)?;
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
        view.pattern_candidates(head.id, &all, true)?
            .candidates()
            .is_empty()
    );
    let cross = view.pattern_candidates(head.id, &all, false)?;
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
    assert_eq!(view.pattern_candidates(head.id, &all, false)?, cross);
    Ok(())
}

#[test]
fn request_snapshot_keeps_words_frequencies_and_trigrams_through_compaction() -> TestResult {
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::request_snapshot_keeps_words_frequencies_and_trigrams_through_compaction"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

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
                source_key: fixture_file_key_1.clone(),
                executable: false,
                angular: false,
                lexical: Some(LexicalRows::Encoded(&bytes)),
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
        let hits = snapshot.search_lexical(&query, QueryPhase::Precise, None)?;
        assert_eq!(hits.matches().len(), matches);
        assert_eq!(
            snapshot.lexical_frequencies(&terms)?.rows_holding("before"),
            u64::try_from(matches)?
        );
        assert_eq!(
            snapshot
                .pattern_candidates(&filter, true)?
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
    let fixture_file_key_1 = rift_core::FileKey::released(
        concat!(
            module_path!(),
            "::each_generation_keeps_its_exact_document_range_through_compaction"
        )
        .to_owned(),
        "1".to_owned(),
        "source".to_owned(),
    );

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
                source_key: fixture_file_key_1.clone(),
                executable: false,
                angular: false,
                lexical: Some(LexicalRows::Encoded(&bytes)),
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
        let hits = snapshot.search_lexical(&query, QueryPhase::Precise, None)?;
        assert_eq!(hits.matches().len(), 1);
        assert_eq!(hits.matches()[0].file_range(), Some(&range));
        assert_eq!(
            snapshot
                .lexical_frequencies(&terms)?
                .rows_holding("searchable"),
            1
        );
        let rows = snapshot.pattern_candidates(&filter, true)?;
        assert_eq!(rows.candidates()[0].spans(), &[range]);
    }
    Ok(())
}

#[test]
fn a_generation_keeps_added_units_and_applies_removals() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "p")?
        .ok_or("missing repository")?;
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
    let published = view.publish_with(
        Some(base.id),
        Some(base.id),
        "over",
        None,
        &[lexical_projection(&b, "beta", &b_bytes)],
        mark_ready,
    )?;
    let PublishResult::Published(added) = published else {
        panic!("publication conflict")
    };
    assert_eq!(view.head()?, Some(added.clone()));
    assert_eq!(
        view.search_lexical(
            added.id,
            &ParsedQuery::parse("alpha beta")?,
            QueryPhase::Broad,
            None
        )?
        .matches()
        .len(),
        2
    );
    let replaced = [
        GenerationChange {
            path: &a,
            file: None,
        },
        lexical_projection(&b, "beta", &b_bytes),
    ];
    assert!(matches!(
        view.publish_with(
            Some(added.id),
            Some(added.id),
            "moved",
            None,
            &replaced,
            mark_ready
        )?,
        PublishResult::Published(_)
    ));
    Ok(())
}

/// A document takes the row id its words took, also after compaction freed the highest ids,
/// and one written beside others ranks as in a table filled at once.
#[test]
fn documents_share_the_row_ids_of_their_words_across_publications() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "row ids")?
        .expect("Git view");
    let paths = [ProjectPath::new("a.ts")?, ProjectPath::new("b.ts")?];
    let documents = |path: &str, words: &[&str]| {
        words
            .iter()
            .enumerate()
            .map(|(index, text)| LexicalDocumentRecord {
                identity: format!("file/{path}#{index}"),
                ..document(path, text, "gamma alpha")
            })
            .collect::<Vec<_>>()
    };
    let kept = documents("a.ts", &["alpha alphabet", "beta gamma alpha alpha"]);
    let mut head = None;
    for (revision, words) in [
        ("first", &["alpha", "beta beta", "gamma"][..]),
        ("second", &["gamma alpha beta"][..]),
        ("third", &["alpha gamma", "a a", "café 界 alpha"][..]),
    ] {
        let edited = documents("b.ts", words);
        let (kept_rows, edited_rows) = (serde_json::to_vec(&kept)?, serde_json::to_vec(&edited)?);
        let mut changes = vec![lexical_projection(&paths[1], revision, &edited_rows)];
        if head.is_none() {
            changes.push(lexical_projection(&paths[0], "kept", &kept_rows));
        }
        let published = staged(&view, head, revision, &changes)?.id;
        head = Some(published);
        let items = kept.iter().chain(&edited).collect::<Vec<_>>();
        assert_matches_native(&view, published, &items, &paths)?;
        WorkspaceContentCache::compact_repository(tmp.path())?;
        assert_matches_native(&view, published, &items, &paths)?;
        let (documents, paired) = view.read("pair documents with words", |db| {
            db.query_row(
                "SELECT (SELECT count(*) FROM repo_lexical_documents),
                        (SELECT count(*) FROM repo_lexical_documents d
                         JOIN repo_lexical_fts_docsize w ON w.id=d.id)",
                [],
                |row| Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?)),
            )
        })?;
        let stored = u32::try_from(items.len())?;
        assert_eq!((documents, paired), (stored, stored), "{revision}");
    }
    Ok(())
}

fn declaration(path: &str, identity: &str, name: &str, offset: i64) -> LexicalDocumentRecord {
    LexicalDocumentRecord {
        identity: identity.to_owned(),
        path: path.to_owned(),
        kind: "symbol".into(),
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

const LARGE_PATH: &str = "large.py";

/// The source of a file with one function per entry of `functions`, and its encoded rows:
/// one per function, then the text in pieces.
fn large_file(functions: &[(String, String)]) -> serde_json::Result<(String, Vec<u8>)> {
    let mut source = String::new();
    let mut records = Vec::with_capacity(functions.len());
    for (name, body) in functions {
        let text = format!("def {name}(): {body}\n");
        records.push(LexicalDocumentRecord {
            byte_offset: None,
            byte_length: i64::try_from(text.len()).expect("fixture byte length"),
            signature: Some(body.clone()),
            ..declaration(LARGE_PATH, &format!("symbol/{name}"), name, 0)
        });
        source.push_str(&text);
    }
    for (index, piece) in crate::chunk::text_chunks(&source, 16 << 10)
        .iter()
        .enumerate()
    {
        records.push(LexicalDocumentRecord {
            identity: format!("{LARGE_PATH}#{index}"),
            byte_offset: Some(i64::try_from(piece.byte_offset()).expect("fixture offset")),
            ..document(LARGE_PATH, piece.content(), "")
        });
    }
    assert!(
        source.len() >= KEPT_SOURCE_BYTES_MIN,
        "the file is a large one"
    );
    Ok((source, serde_json::to_vec(&records)?))
}

/// What searches of every kind answer over `generation`, ranks and places included.
fn answers(
    view: &RepositoryView,
    generation: i64,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let mut answers = Vec::new();
    for text in [
        "alpha",
        "gamma3",
        "\"alpha gamma3\"",
        "f17",
        "edited alpha",
        "inserted",
    ] {
        let query = ParsedQuery::parse(text)?;
        for phase in [QueryPhase::Precise, QueryPhase::Broad] {
            let ranking = view.search_lexical(generation, &query, phase, None)?;
            answers.extend(ranking.matches().iter().map(|hit| {
                format!(
                    "{text} {phase:?}: {} {} {:?} {:?}",
                    hit.identity().as_str(),
                    hit.rank(),
                    hit.fields(),
                    hit.file_range()
                )
            }));
        }
        let frequencies = view.lexical_frequencies(generation, &BodyTerms::of(&query))?;
        answers.push(format!("{text}: {frequencies:?}"));
    }
    for text in ["gam", "edi"] {
        let filter =
            rift_ranking::Prefilter::Literal(std::collections::BTreeSet::from([text.to_owned()]));
        answers.push(format!(
            "{text}: {:?}",
            view.pattern_candidates(generation, &filter, true)?
        ));
    }
    Ok(answers)
}

/// The stored documents, their words, and their trigrams.
fn stored_rows(view: &RepositoryView) -> Result<[usize; 3], Box<dyn std::error::Error>> {
    let counts = view.read("count stored rows", |db| {
        db.query_row(
            "SELECT (SELECT count(*) FROM repo_lexical_documents),
                    (SELECT count(*) FROM repo_lexical_fts),
                    (SELECT count(*) FROM repo_lexical_trigram)",
            [],
            |row| Ok([row.get::<_, u32>(0)?, row.get(1)?, row.get(2)?]),
        )
    })?;
    Ok([
        usize::try_from(counts[0])?,
        usize::try_from(counts[1])?,
        usize::try_from(counts[2])?,
    ])
}

/// An edit of a large file writes the rows it changed, and every search answers as over a
/// store that never held the file before: after an insertion, a change, a removal, a move,
/// changes all over the file, and compactions between them. Earlier generations keep theirs.
#[test]
fn an_edited_large_file_keeps_its_rows_and_searches_as_a_new_store() -> TestResult {
    // Few functions with long bodies: the file is a large one, and a search that finds all of
    // them ranks few rows.
    const FUNCTIONS: usize = 750;
    let open = |root: &std::path::Path| -> Result<RepositoryView, Box<dyn std::error::Error>> {
        init(root);
        Ok(WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "large file")?
            .ok_or("Git view")?)
    };
    let tmp = tempfile::tempdir()?;
    let view = open(tmp.path())?;
    let path = ProjectPath::new(LARGE_PATH)?;
    let mut functions = (0..FUNCTIONS)
        .map(|index| {
            let filler = "paddingpaddingpadding ".repeat(15);
            let body = format!("alpha gamma{} {filler}", index % 11);
            (format!("f{index}"), body)
        })
        .collect::<Vec<_>>();
    let mut head = None;
    let mut earlier = None::<(i64, Vec<String>)>;
    for step in [
        "new", "insert", "change", "compact", "remove", "move", "scatter", "last",
    ] {
        match step {
            "insert" => functions.insert(175, ("inserted".to_owned(), "edited alpha".to_owned())),
            "change" => functions[375].1 = "edited alpha".to_owned(),
            "compact" => {
                assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
                functions[740].1 = "edited alpha".to_owned();
            }
            "remove" => drop(functions.remove(20)),
            "move" => {
                let moved = functions.remove(100);
                functions.insert(500, moved);
            }
            "scatter" => {
                // More changes than a projection names runs.
                for function in functions.iter_mut().step_by(10) {
                    function.1.push_str("edited");
                }
            }
            _ => functions[0].1.push_str("last"),
        }
        let (source, rows) = large_file(&functions)?;
        let documents = serde_json::from_slice::<Vec<serde::de::IgnoredAny>>(&rows)?.len();
        let changes = [lexical_projection(&path, &source, &rows)];
        let before = stored_rows(&view)?[0];
        let generation = staged(&view, head, step, &changes)?.id;
        let written = stored_rows(&view)?[0] - before;
        match step {
            "new" => assert_eq!(written, documents),
            // The short runs between so many changes are written again.
            "scatter" => assert!(written < documents, "{step}: {written} of {documents}"),
            _ => assert!(written < 100, "{step}: {written} of {documents}"),
        }

        let other = tempfile::tempdir()?;
        let new = open(other.path())?;
        // The new store takes the same rows as an index hands them over: not encoded.
        let records = serde_json::from_slice::<Vec<LexicalDocumentRecord>>(&rows)?;
        let mut derived = changes;
        if let Some(file) = &mut derived[0].file {
            file.lexical = Some(LexicalRows::Derived(DerivedRecords(&records)));
        }
        let alone = staged(&new, None, step, &derived)?.id;
        let current = answers(&view, generation)?;
        assert!(
            current == answers(&new, alone)?,
            "{step}: a new store answers the same"
        );
        if let Some((generation, answered)) = &earlier {
            assert!(
                *answered == answers(&view, *generation)?,
                "{step}: the one before"
            );
        }
        head = Some(generation);
        earlier = Some((generation, current));
    }
    let (generation, answered) = earlier.ok_or("a last generation")?;
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    assert!(
        answered == answers(&view, generation)?,
        "compaction changes no answer"
    );
    let (_, rows) = large_file(&functions)?;
    let documents = serde_json::from_slice::<Vec<serde::de::IgnoredAny>>(&rows)?.len();
    let [stored, words, _] = stored_rows(&view)?;
    assert_eq!(
        (stored, words),
        (documents, documents),
        "no unserved row stays"
    );
    Ok(())
}

/// Identity, first byte, and newest holding commit of one history answer.
type HistoryRow = (String, u64, String);

fn history(
    read: &crate::repository_generation::RepositoryRead,
    text: &str,
) -> Result<Vec<HistoryRow>, Box<dyn std::error::Error>> {
    Ok(read
        .search_history(&ParsedQuery::parse(text)?, QueryPhase::Broad, None)?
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
fn a_failed_batch_withholds_only_the_uncertain_history_matches_until_retry() -> TestResult {
    use std::collections::BTreeMap;

    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "history")?
        .ok_or("repository")?;
    let (a, b) = (ProjectPath::new("a.rs")?, ProjectPath::new("b.rs")?);
    let source = |path, text| GenerationChange {
        path,
        file: Some(GenerationFile::source(
            text,
            crate::test_capture(text),
            false,
        )),
    };
    let first = view.publish_commit("first", None, &[source(&a, "a1"), source(&b, "b1")])?;
    let middle = view.publish_commit(
        "middle",
        Some(first.id),
        &[source(&a, "a2"), source(&b, "b2")],
    )?;
    let last = view.publish_commit(
        "last",
        Some(middle.id),
        &[
            GenerationChange {
                path: &a,
                file: None,
            },
            GenerationChange {
                path: &b,
                file: None,
            },
        ],
    )?;
    let versions = BTreeMap::from([
        (
            a.clone(),
            encode(&[declaration("a.rs", "sym/a", "beacon", 0)])?,
        ),
        (
            b.clone(),
            encode(&[declaration("b.rs", "sym/b", "signal", 0)])?,
        ),
    ]);
    assert_eq!(view.fill_history(first.id, &versions)?, 2);
    // Roll back the first batch. The next one records a real, empty projection.
    assert!(
        view.fill_history(middle.id, &BTreeMap::from([(a.clone(), vec![])]))
            .is_err()
    );
    assert_eq!(
        view.fill_history(middle.id, &BTreeMap::from([(b, encode(&[])?)]))?,
        1
    );
    let before = view.pin_generation(last.id)?;
    assert!(history(&before, "beacon")?.is_empty());
    assert_eq!(
        history(&before, "beacon signal")?,
        [("sym/b".to_owned(), 0, "first".to_owned())]
    );

    // Give the writer its retry while the first reader holds its snapshot.
    let retry = BTreeMap::from([(a, encode(&[declaration("a.rs", "sym/a", "beacon", 8)])?)]);
    assert_eq!(view.fill_history(middle.id, &retry)?, 1);
    assert!(history(&before, "beacon")?.is_empty());
    let after = before.second()?.ok_or("new snapshot")?;
    assert_eq!(
        history(&after, "beacon")?,
        [("sym/a".to_owned(), 8, "middle".to_owned())]
    );
    Ok(())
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
            crate::test_capture(text),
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
    let retired = read.search_history(&ParsedQuery::parse("retired")?, QueryPhase::Broad, None)?;
    assert_eq!(retired[0].generation(), c1.id);
    assert_eq!(read.history_text(&retired[0])?.as_deref(), Some("b1 text"));
    // Every distinct historical identity is retained.
    let both = read.search_history(
        &ParsedQuery::parse("signal retired")?,
        QueryPhase::Broad,
        None,
    )?;
    assert_eq!(
        both.iter()
            .map(|matched| matched.lexical().identity().as_str())
            .collect::<std::collections::BTreeSet<_>>(),
        std::collections::BTreeSet::from(["sym/a/beacon", "sym/b/retired"])
    );
    // A second snapshot of the same generation answers the same rows on its own connection.
    let second = read.second()?.expect("the store holds the generation");
    assert_eq!(history(&second, "retired")?, history(&read, "retired")?);
    // The served tree's own answer is unchanged.
    let current = read.search_lexical(&ParsedQuery::parse("steady")?, QueryPhase::Broad, None)?;
    assert_eq!(current.matches().len(), 1);
    Ok(())
}

/// The history of a large file leaves out each declaration the served tree holds, whether
/// the last write of the file wrote its row or kept it, and answers the one an edit removed.
#[test]
fn history_leaves_out_the_kept_rows_of_an_edited_large_file() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "history of a large file")?
        .ok_or("Git view")?;
    let path = ProjectPath::new("large.rs")?;
    let row = |identity: &str, name: &str, offset: i64| {
        declaration("large.rs", &format!("sym/{identity}"), name, offset)
    };
    let sources = ["a", "b", "c"].map(|text| text.repeat(KEPT_SOURCE_BYTES_MIN));
    let committed = [
        row("steady", "steady", 0),
        row("changed", "changed", 10),
        row("retired", "retired", 20),
    ];
    let edited = [
        row("inserted", "inserted", 0),
        row("steady", "steady", 10),
        row("changed", "changed twice", 20),
    ];
    let (committed_rows, edited_rows) = (
        serde_json::to_vec(&committed)?,
        serde_json::to_vec(&edited)?,
    );
    let c1 = view.publish_commit(
        "c1",
        None,
        &[lexical_projection(&path, &sources[0], &committed_rows)],
    )?;
    let c2 = view.publish_commit(
        "c2",
        Some(c1.id),
        &[lexical_projection(&path, &sources[1], &committed_rows)],
    )?;
    let versions = std::collections::BTreeMap::from([(path.clone(), encode(&committed)?)]);
    for commit in [&c1, &c2] {
        assert_eq!(view.fill_history(commit.id, &versions)?, 1);
    }
    let changes = [lexical_projection(&path, &sources[2], &edited_rows)];
    let served = match view.publish_with(None, Some(c2.id), "work", None, &changes, mark_ready)? {
        PublishResult::Published(head) => head,
        PublishResult::Conflict => return Err("work conflicted".into()),
    };
    let kept: u32 = view.read("count kept rows", |db| {
        db.query_row(
            "SELECT v.kept FROM repo_paths p JOIN repo_lexical_projections v ON v.id=p.lexical
             WHERE p.generation=?1",
            [served.id],
            |row| row.get(0),
        )
    })?;
    assert_eq!(
        kept, 1,
        "the edit keeps the row of the declaration it moved"
    );
    for compacted in [false, true] {
        if compacted {
            assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
        }
        let read = view.pin_generation(served.id)?;
        for text in ["steady", "changed"] {
            assert!(
                history(&read, text)?.is_empty(),
                "{text}, compacted: {compacted}"
            );
        }
        assert_eq!(
            history(&read, "retired")?,
            [("sym/retired".to_owned(), 20, "c2".to_owned())],
            "compacted: {compacted}"
        );
    }
    Ok(())
}

type LiveRows = (Vec<(String, i64)>, live::Totals);

/// The projections `generation` serves, as a query of it reads them, and as its parents
/// give them.
fn live_rows(
    view: &RepositoryView,
    generation: i64,
) -> Result<(LiveRows, LiveRows), rift_error::RiftError> {
    view.read("read the served projections", |db| {
        let rows = |live: live::Live| -> rusqlite::Result<LiveRows> {
            let rows = db
                .prepare(&format!(
                    "{} SELECT path,lexical FROM live ORDER BY path",
                    live.with
                ))?
                .query_map([live.key], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok((rows, live.totals))
        };
        let read = live::Live::of(db, generation)?;
        let derived = live::Live::derived(db, generation)?;
        Ok((rows(read)?, rows(derived)?))
    })
}

/// The projections stored for every checkout.
fn stored_live_rows(view: &RepositoryView) -> Result<i64, rift_error::RiftError> {
    view.read("count the stored projections", |db| {
        db.query_row("SELECT count(*) FROM repo_live", [], |row| row.get(0))
    })
}

/// Edits, additions, removals and a compaction leave the projections stored beside the head
/// equal to those its generations give, and a query answers the same from either.
#[test]
fn the_projections_stored_beside_the_head_follow_every_publication() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "live")?
        .ok_or("missing repository")?;
    let paths = ["a.txt", "b.txt", "c.txt", "d.txt"]
        .into_iter()
        .map(ProjectPath::new)
        .collect::<Result<Vec<_>, _>>()?;
    // Each publication names the text each path takes, or none for a removed one.
    let publications: [&[(usize, Option<&str>)]; 6] = [
        &[
            (0, Some("alpha beta")),
            (1, Some("alpha alpha gamma")),
            (2, Some("beta")),
        ],
        &[(0, Some("gamma alpha beta beta"))],
        &[(1, None)],
        &[(3, Some("alpha")), (2, None)],
        &[(1, Some("alpha gamma"))],
        &[],
    ];
    let query = ParsedQuery::parse("alpha gamma")?;
    let terms = BodyTerms::of(&query);
    let prefilter =
        rift_ranking::Prefilter::Literal(std::collections::BTreeSet::from(["alp".to_owned()]));
    let answers = |generation: i64| -> Result<_, rift_error::RiftError> {
        let ranked = view.search_lexical(generation, &query, QueryPhase::Broad, None)?;
        let ranked = ranked
            .matches()
            .iter()
            .map(|found| (found.path().clone(), found.rank().to_bits()))
            .collect::<Vec<_>>();
        Ok((
            ranked,
            view.lexical_frequencies(generation, &terms)?,
            view.pattern_candidates(generation, &prefilter, true)?,
        ))
    };
    let mut head = None;
    let mut earlier = Vec::new();
    for (index, publication) in publications.into_iter().enumerate() {
        let encoded = publication
            .iter()
            .map(|(path, text)| {
                text.map(|text| serde_json::to_vec(&[document(paths[*path].as_str(), text, "")]))
                    .transpose()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let changes = publication
            .iter()
            .zip(&encoded)
            .map(|((path, text), bytes)| match text.zip(bytes.as_deref()) {
                Some((text, bytes)) => lexical_projection(&paths[*path], text, bytes),
                None => GenerationChange {
                    path: &paths[*path],
                    file: None,
                },
            })
            .collect::<Vec<_>>();
        let published = staged(&view, head, &format!("tree {index}"), &changes)?.id;
        let (read, derived) = live_rows(&view, published)?;
        assert_eq!(read, derived, "publication {index}");
        assert_eq!(stored_live_rows(&view)?, i64::try_from(derived.0.len())?);
        if head != Some(published) {
            earlier.push((published, answers(published)?));
        }
        head = Some(published);
    }
    // Every generation but the last left the head, so its set comes from its parents now.
    for (generation, before) in &earlier {
        assert_eq!(&answers(*generation)?, before, "generation {generation}");
    }
    let head = head.ok_or("a head")?;
    let before = live_rows(&view, head)?;
    WorkspaceContentCache::compact_repository(tmp.path())?;
    assert_eq!(live_rows(&view, head)?, before);
    Ok(())
}

/// The set lost a file. The publication that writes the file counts another number of
/// documents than the generation does, and a compaction compares every file.
#[test]
fn a_stored_set_that_lost_a_file_is_written_again() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "live")?
        .ok_or("missing repository")?;
    let (a, b) = (ProjectPath::new("a.txt")?, ProjectPath::new("b.txt")?);
    let encoded =
        |path: &ProjectPath, text| serde_json::to_vec(&[document(path.as_str(), text, "")]);
    let (alpha, beta) = (encoded(&a, "alpha")?, encoded(&b, "beta")?);
    let first = staged(
        &view,
        None,
        "first",
        &[
            lexical_projection(&a, "alpha", &alpha),
            lexical_projection(&b, "beta", &beta),
        ],
    )?;
    let database =
        WorkspaceContentCache::repository_database_path(tmp.path())?.ok_or("Git database")?;
    let lose = |path: &ProjectPath| {
        Connection::open(&database)?.execute("DELETE FROM repo_live WHERE path=?1", [path.as_str()])
    };

    assert_eq!(lose(&a)?, 1);
    let gamma = encoded(&a, "gamma")?;
    let edit = [lexical_projection(&a, "gamma", &gamma)];
    let edited = staged(&view, Some(first.id), "edited", &edit)?;
    let (read, derived) = live_rows(&view, edited.id)?;
    assert_eq!(read, derived, "after the edit of the lost file");
    assert_eq!(read.0.len(), 2);

    assert_eq!(lose(&b)?, 1);
    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    let (read, derived) = live_rows(&view, edited.id)?;
    assert_eq!(read, derived, "after the compaction");
    assert_eq!(read.0.len(), 2);
    Ok(())
}

/// A worktree that starts over the main checkout's generation, moves on, and is removed
/// keeps its own set, and leaves the main checkout's as it was.
#[test]
fn each_checkout_stores_the_projections_of_its_own_head() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("main");
    let linked = tmp.path().join("linked");
    std::fs::create_dir(&root)?;
    init(&root);
    std::fs::write(root.join("a.txt"), "alpha")?;
    rift_history::fixture::commit_all(&root, "add the file");
    let linked_name = linked.to_str().ok_or("fixture path")?;
    rift_history::fixture::git(&root, &["worktree", "add", "--detach", linked_name]);
    let open = |root: &std::path::Path| -> Result<RepositoryView, Box<dyn std::error::Error>> {
        WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "live")?
            .ok_or_else(|| "missing repository".into())
    };
    let (main, worktree) = (open(&root)?, open(&linked)?);
    let a = ProjectPath::new("a.txt")?;
    let b = ProjectPath::new("b.txt")?;
    let (a_bytes, b_bytes) = (
        serde_json::to_vec(&[document(a.as_str(), "alpha", "")])?,
        serde_json::to_vec(&[document(b.as_str(), "beta", "")])?,
    );
    let base = staged(
        &main,
        None,
        "base",
        &[
            lexical_projection(&a, "alpha", &a_bytes),
            lexical_projection(&b, "beta", &b_bytes),
        ],
    )?;
    let edited = serde_json::to_vec(&[document(a.as_str(), "gamma", "")])?;
    let PublishResult::Published(over) = worktree.publish_with(
        None,
        Some(base.id),
        "worktree",
        None,
        &[lexical_projection(&a, "gamma", &edited)],
        mark_ready,
    )?
    else {
        return Err("the worktree publication conflicted".into());
    };
    let removed = GenerationChange {
        path: &b,
        file: None,
    };
    let next = staged(&main, Some(base.id), "main edit", &[removed])?;
    for (view, generation, files) in [(&worktree, over.id, 2), (&main, next.id, 1)] {
        let (read, derived) = live_rows(view, generation)?;
        assert_eq!(read, derived);
        assert_eq!(read.0.len(), files);
    }
    assert_eq!(stored_live_rows(&main)?, 3);
    rift_history::fixture::git(&root, &["worktree", "remove", "--force", linked_name]);
    WorkspaceContentCache::compact_repository(&root)?;
    assert_eq!(
        stored_live_rows(&main)?,
        1,
        "a removed worktree takes its set along"
    );
    let (read, derived) = live_rows(&main, next.id)?;
    assert_eq!(read, derived);
    Ok(())
}

/// One row of a file: its identity, kind, first byte, then the texts of its name,
/// signature, documentation and, for a row of file text, its content.
type Row = (&'static str, &'static str, i64, [Option<&'static str>; 4]);

const HEAD: Row = (
    "head",
    "symbol",
    0,
    [Some("alpha"), Some("gamma"), Some("beta a a"), None],
);
const TWIN: Row = (
    "twin",
    "symbol",
    20,
    [Some("gamma"), None, Some("alpha"), None],
);
const SECOND_TWIN: Row = (
    "twin#1",
    "symbol",
    40,
    [Some("gamma"), None, Some("alpha"), None],
);
const TEXT: Row = (
    "text#0",
    "text_file",
    0,
    [None, None, None, Some("alpha gamma")],
);
const SAME_TEXT: Row = (
    "text#1",
    "text_file",
    60,
    [None, None, None, Some("alpha gamma")],
);
const UNLIKE: Row = ("unlike", "symbol", 0, [Some("beta"), None, None, None]);

/// The rows two files hold after each of a line of edits. Every edit leaves a row that reads
/// like one stored before and differs from it in one thing.
const MOVED_ROWS: &[(&str, &[Row], &[Row])] = &[
    (
        "start",
        &[HEAD, TWIN, SECOND_TWIN, TEXT, SAME_TEXT],
        &[UNLIKE],
    ),
    (
        "a line above every row",
        &[
            ("head", "symbol", 7, HEAD.3),
            ("twin", "symbol", 27, TWIN.3),
            ("twin#1", "symbol", 47, TWIN.3),
            (
                "text#0",
                "text_file",
                0,
                [None, None, None, Some("a alpha gamma")],
            ),
            ("text#1", "text_file", 67, SAME_TEXT.3),
        ],
        &[UNLIKE],
    ),
    (
        "one of two equal rows removed",
        &[HEAD, TWIN, TEXT, SAME_TEXT],
        &[UNLIKE],
    ),
    (
        "the removed row back, and a third one",
        &[
            HEAD,
            TWIN,
            SECOND_TWIN,
            ("twin#2", "symbol", 50, TWIN.3),
            TEXT,
            SAME_TEXT,
        ],
        &[UNLIKE],
    ),
    (
        "two rows in the other order",
        &[
            ("twin", "symbol", 0, TWIN.3),
            ("head", "symbol", 20, HEAD.3),
            SECOND_TWIN,
            SAME_TEXT,
            TEXT,
        ],
        &[UNLIKE],
    ),
    (
        "a row of another kind",
        &[
            ("head", "text_file", 0, HEAD.3),
            TWIN,
            SECOND_TWIN,
            TEXT,
            SAME_TEXT,
        ],
        &[UNLIKE],
    ),
    (
        "a word in another column",
        &[
            (
                "head",
                "symbol",
                0,
                [Some("alpha"), Some("beta a a"), Some("gamma"), None],
            ),
            TWIN,
            SECOND_TWIN,
            TEXT,
            SAME_TEXT,
        ],
        &[UNLIKE],
    ),
    (
        "a row under another identity",
        &[
            ("renamed", "symbol", 0, HEAD.3),
            TWIN,
            SECOND_TWIN,
            TEXT,
            SAME_TEXT,
        ],
        &[UNLIKE],
    ),
    (
        "two rows that trade their texts",
        &[
            ("head", "symbol", 0, TWIN.3),
            ("twin", "symbol", 20, HEAD.3),
            SECOND_TWIN,
            TEXT,
            SAME_TEXT,
        ],
        &[UNLIKE],
    ),
    (
        "a row moved to the other file",
        &[TWIN, SECOND_TWIN, TEXT, SAME_TEXT],
        &[UNLIKE, ("head", "symbol", 20, HEAD.3)],
    ),
    (
        "every row moved to the other file",
        &[],
        &[HEAD, TWIN, SECOND_TWIN, TEXT, SAME_TEXT],
    ),
    (
        "start again",
        &[HEAD, TWIN, SECOND_TWIN, TEXT, SAME_TEXT],
        &[UNLIKE],
    ),
];

/// The stored form of `rows` in `path`. An identity names its file, as a served one does.
fn records(path: &ProjectPath, rows: &[Row]) -> Vec<LexicalDocumentRecord> {
    rows.iter()
        .map(|(identity, kind, offset, texts)| {
            let [name, signature, documentation, content] =
                texts.map(|text| text.map(str::to_owned));
            LexicalDocumentRecord {
                identity: format!("{path}/{identity}"),
                path: path.as_str().to_owned(),
                kind: (*kind).to_owned(),
                byte_length: content.as_ref().map_or(8, |text| {
                    i64::try_from(text.len()).expect("fixture byte length")
                }),
                byte_offset: Some(*offset),
                name,
                qualified_name: None,
                identifier_terms: None,
                signature,
                documentation,
                file_content: content,
            }
        })
        .collect()
}

/// The bytes of a large source, whose unchanged rows a write can keep: the fewest.
const LARGE: usize = KEPT_SOURCE_BYTES_MIN;

/// One file of a state: its rows, their encoding, and a source that holds the text of each
/// row at its place.
struct MovedFile {
    rows: Vec<LexicalDocumentRecord>,
    encoded: Vec<u8>,
    source: String,
}

impl MovedFile {
    /// The file of `rows`, its source filled up to `bytes`.
    fn new(
        rows: Vec<LexicalDocumentRecord>,
        bytes: usize,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut source = vec![b' '; bytes];
        for row in &rows {
            let Some(text) = &row.file_content else {
                continue;
            };
            let start = usize::try_from(row.byte_offset.unwrap_or_default())?;
            let end = start + text.len();
            source.resize(source.len().max(end), b' ');
            source[start..end].copy_from_slice(text.as_bytes());
        }
        Ok(Self {
            encoded: serde_json::to_vec(&rows)?,
            source: String::from_utf8(source)?,
            rows,
        })
    }
}

/// The queries a stored tree is compared by. Each row of a tree matches one of them.
const MOVED_QUERIES: [&str; 5] = ["alpha", "beta", "gamma", "alpha gamma", "\"a a\" beta"];

/// One tree of two files that [`MOVED_ROWS`] or [`many_rows`] describes.
struct Moved {
    name: &'static str,
    files: [MovedFile; 2],
    /// What a table filled with the rows at once answers to each of [`MOVED_QUERIES`], first
    /// precise and then broad.
    ranked: Vec<[Vec<(String, f64, FieldSet)>; 2]>,
}

impl Moved {
    fn new(name: &'static str, files: [MovedFile; 2]) -> Result<Self, Box<dyn std::error::Error>> {
        let native = Native::of(&files.iter().flat_map(|file| &file.rows).collect::<Vec<_>>())?;
        let mut ranked = Vec::with_capacity(MOVED_QUERIES.len());
        for text in MOVED_QUERIES {
            let query = ParsedQuery::parse(text)?;
            ranked.push([
                native.ranked(&query, QueryPhase::Precise, None, u32::MAX)?,
                native.ranked(&query, QueryPhase::Broad, None, u32::MAX)?,
            ]);
        }
        Ok(Self {
            name,
            files,
            ranked,
        })
    }

    /// Every state of [`MOVED_ROWS`], each source filled up to `bytes`.
    fn every(
        paths: &[ProjectPath; 2],
        bytes: usize,
    ) -> Result<Vec<Self>, Box<dyn std::error::Error>> {
        let mut states = Vec::new();
        for &(name, first, second) in MOVED_ROWS {
            let files = [
                MovedFile::new(records(&paths[0], first), bytes)?,
                MovedFile::new(records(&paths[1], second), bytes)?,
            ];
            states.push(Self::new(name, files)?);
        }
        Ok(states)
    }

    fn rows(&self) -> impl Iterator<Item = &LexicalDocumentRecord> + Clone {
        self.files.iter().flat_map(|file| &file.rows)
    }

    fn changes<'a>(&'a self, paths: &'a [ProjectPath; 2]) -> [GenerationChange<'a>; 2] {
        [0, 1].map(|index| {
            let file = &self.files[index];
            lexical_projection(&paths[index], &file.source, &file.encoded)
        })
    }

    /// Asserts that `generation` answers as a table filled with these rows at once: ranks,
    /// columns, word counts, and the place and kind of each row.
    fn assert_stored(&self, view: &RepositoryView, generation: i64) -> TestResult {
        let items = || self.rows();
        let mut placed = std::collections::BTreeSet::new();
        for (text, expected) in MOVED_QUERIES.into_iter().zip(&self.ranked) {
            let query = ParsedQuery::parse(text)?;
            let phases = [QueryPhase::Precise, QueryPhase::Broad];
            for (phase, expected) in phases.into_iter().zip(expected) {
                let ranked = view.search_lexical(generation, &query, phase, None)?;
                placed.extend(ranked.matches().iter().map(|found| {
                    (
                        found.identity().as_str().to_owned(),
                        found.path().as_str().to_owned(),
                        found.kind().stored_value().to_owned(),
                        found.file_range().map(|range| (range.start, range.end)),
                    )
                }));
                let ranked = ranked
                    .matches()
                    .iter()
                    .map(|found| {
                        let identity = found.identity().as_str().to_owned();
                        (identity, found.rank(), found.fields())
                    })
                    .collect::<Vec<_>>();
                assert_eq!(&ranked, expected, "{}: {phase:?} {text}", self.name);
            }
        }
        for word in ["alpha", "beta", "gamma"] {
            let query = ParsedQuery::parse(word)?;
            let holding = items()
                .filter_map(|row| row.file_content.as_ref())
                .filter(|text| text.split(' ').any(|held| held == word))
                .count();
            let counted = view.lexical_frequencies(generation, &BodyTerms::of(&query))?;
            assert_eq!(
                counted.rows_holding(word),
                u64::try_from(holding)?,
                "{}: {word}",
                self.name
            );
        }
        let expected = items()
            .map(|row| -> Result<_, std::num::TryFromIntError> {
                let start = u64::try_from(row.byte_offset.unwrap_or_default())?;
                let end = start + u64::try_from(row.byte_length)?;
                Ok((
                    row.identity.clone(),
                    row.path.clone(),
                    row.kind.clone(),
                    Some((start, end)),
                ))
            })
            .collect::<Result<_, _>>()?;
        assert_eq!(placed, expected, "{}", self.name);

        let prefilter =
            rift_ranking::Prefilter::Literal(std::collections::BTreeSet::from(["alp".to_owned()]));
        let found = view.pattern_candidates(generation, &prefilter, true)?;
        let mut spans = found
            .candidates()
            .iter()
            .flat_map(|file| {
                let spans = file.spans().iter();
                spans.map(|span| (file.path().as_str().to_owned(), span.start, span.end))
            })
            .collect::<Vec<_>>();
        spans.sort_unstable();
        let mut texts = items()
            .filter(|row| {
                row.file_content
                    .as_ref()
                    .is_some_and(|text| text.contains("alp"))
            })
            .map(|row| -> Result<_, std::num::TryFromIntError> {
                let start = u64::try_from(row.byte_offset.unwrap_or_default())?;
                Ok((
                    row.path.clone(),
                    start,
                    start + u64::try_from(row.byte_length)?,
                ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        texts.sort_unstable();
        assert_eq!(spans, texts, "{}", self.name);
        Ok(())
    }
}

/// The documents stored, and the rows of the word index and of both trigram indexes.
fn stored_counts(view: &RepositoryView) -> Result<[u32; 3], rift_error::RiftError> {
    view.read("count stored rows", |db| {
        let count = |table: &str| {
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get::<_, u32>(0)
            })
        };
        Ok([
            count("repo_lexical_documents")?,
            count("repo_lexical_fts")?,
            count("repo_lexical_trigram")? + count("repo_lexical_piece_trigram")?,
        ])
    })
}

/// Edits that move, copy, retype and rename rows are each stored as a table filled at once
/// holds them, before and after a compaction, which leaves the rows of the last tree alone.
/// The earlier generations answer as before.
#[test]
fn rows_that_read_like_stored_ones_are_stored_as_they_are_now() -> TestResult {
    let paths = [ProjectPath::new("a.ts")?, ProjectPath::new("b.ts")?];
    assert_each_is_stored(&paths, &Moved::every(&paths, 0)?)
}

/// The same edits of large files, whose writes keep the rows an edit left as they were.
#[test]
fn rows_of_large_files_that_read_like_stored_ones_are_stored_as_they_are_now() -> TestResult {
    let paths = [ProjectPath::new("a.ts")?, ProjectPath::new("b.ts")?];
    assert_each_is_stored(&paths, &Moved::every(&paths, LARGE)?)
}

/// A large file of many rows: scattered edits, lines above the text, a block moved to the
/// end, nearly every row gone, and every row back.
#[test]
fn a_large_file_with_many_edits_is_stored_as_it_is_now() -> TestResult {
    let paths = [ProjectPath::new("a.ts")?, ProjectPath::new("b.ts")?];
    assert_each_is_stored(&paths, &many_rows(&paths)?)
}

/// Trees whose first file holds many declarations and as many rows of text.
fn many_rows(paths: &[ProjectPath; 2]) -> Result<Vec<Moved>, Box<dyn std::error::Error>> {
    const MANY: usize = 240;
    let text_bytes = LARGE / MANY;
    let declared = |index: usize, word: &str| {
        let offset = i64::try_from(index * 10).expect("fixture offset");
        LexicalDocumentRecord {
            signature: Some(format!("name{index} {word}")),
            ..declaration("a.ts", &format!("a.ts/{index}"), "alpha", offset)
        }
    };
    let texts = |moved: usize| {
        (0..MANY).map(move |index| {
            let word = if index % 5 == 0 { "alpha " } else { "gamma " };
            LexicalDocumentRecord {
                identity: format!("a.ts/text#{index}"),
                name: None,
                byte_offset: Some(
                    i64::try_from(moved + index * text_bytes).expect("fixture offset"),
                ),
                documentation: None,
                ..document("a.ts", &format!("{word:x<text_bytes$}"), "")
            }
        })
    };
    let start = || (0..MANY).map(|index| declared(index, "gamma"));
    let scattered = (0..MANY)
        .map(|index| declared(index, if index % 3 == 0 { "beta" } else { "gamma" }))
        .chain(texts(0));
    let turned = (0..MANY)
        .map(|index| {
            let place = if index < 50 { index + MANY } else { index };
            let offset = i64::try_from(place * 10).expect("fixture offset");
            LexicalDocumentRecord {
                byte_offset: Some(offset),
                ..declared(index, "gamma")
            }
        })
        .chain(texts(0));
    let states: [(&'static str, Vec<LexicalDocumentRecord>); 7] = [
        ("start", start().chain(texts(0)).collect()),
        ("scattered edits", scattered.collect()),
        ("the edits taken back", start().chain(texts(0)).collect()),
        ("lines above the text", start().chain(texts(7)).collect()),
        ("a block moved to the end", turned.collect()),
        ("one row left", start().skip(7).take(1).collect()),
        ("every row back", start().chain(texts(0)).collect()),
    ];
    states
        .into_iter()
        .map(|(name, rows)| -> Result<_, Box<dyn std::error::Error>> {
            let files = [
                MovedFile::new(rows, LARGE)?,
                MovedFile::new(records(&paths[1], &[UNLIKE]), 0)?,
            ];
            Moved::new(name, files)
        })
        .collect()
}

/// Publishes `states` one after the other, first without a compaction between them and then,
/// over the last of them, again with one after each, and asserts what each generation answers.
fn assert_each_is_stored(paths: &[ProjectPath; 2], states: &[Moved]) -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(tmp.path())?
        .repository_view(&SymbolNamespace::Local, "moved rows")?
        .ok_or("missing repository")?;
    for is_compacted in [false, true] {
        let mut head = view.head()?.map(|head| head.id);
        let mut earlier = Vec::new();
        for (round, state) in states.iter().enumerate() {
            let revision = format!("{is_compacted} {round}");
            let published = staged(&view, head, &revision, &state.changes(paths))?.id;
            state.assert_stored(&view, published)?;
            head = Some(published);
            if is_compacted {
                WorkspaceContentCache::compact_repository(tmp.path())?;
                state.assert_stored(&view, published)?;
                let texts = state.rows().filter(|row| row.file_content.is_some());
                let rows = u32::try_from(state.rows().count())?;
                let texts = u32::try_from(texts.count())?;
                assert_eq!(stored_counts(&view)?, [rows, rows, texts], "{revision}");
            } else {
                earlier.push((published, state));
            }
        }
        for (generation, state) in earlier {
            state.assert_stored(&view, generation)?;
        }
    }
    Ok(())
}

/// Two checkouts start from one tree and take the edits in opposite order, so each keeps
/// rows the other dropped. Each answers for its own tree after every write of the other,
/// after a compaction, and once the other is gone.
#[test]
fn a_row_one_checkout_drops_stays_for_the_other() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("main");
    let linked = tmp.path().join("linked");
    std::fs::create_dir(&root)?;
    init(&root);
    std::fs::write(root.join("a.txt"), "alpha")?;
    rift_history::fixture::commit_all(&root, "add a file");
    let linked_name = linked.to_str().ok_or("fixture path")?;
    rift_history::fixture::git(&root, &["worktree", "add", "--detach", linked_name]);
    let open = |root: &std::path::Path| -> Result<RepositoryView, Box<dyn std::error::Error>> {
        WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "moved rows")?
            .ok_or_else(|| "missing repository".into())
    };
    let (main, worktree) = (open(&root)?, open(&linked)?);
    let paths = [ProjectPath::new("a.ts")?, ProjectPath::new("b.ts")?];
    let states = Moved::every(&paths, LARGE)?;
    let first = states.first().ok_or("a first state")?;
    let mut main_head = staged(&main, None, "start", &first.changes(&paths))?.id;
    let started =
        worktree.publish_with(None, Some(main_head), "over main", None, &[], mark_ready)?;
    let PublishResult::Published(started) = started else {
        return Err("the worktree starts over main".into());
    };
    let mut worktree_head = started.id;
    first.assert_stored(&worktree, worktree_head)?;

    let mut last = (first, first);
    for (round, state) in states.iter().zip(states.iter().rev()).enumerate() {
        let revision = format!("edit {round}");
        main_head = staged(&main, Some(main_head), &revision, &state.0.changes(&paths))?.id;
        state.0.assert_stored(&main, main_head)?;
        last.1.assert_stored(&worktree, worktree_head)?;
        let revision = format!("worktree edit {round}");
        let changes = state.1.changes(&paths);
        worktree_head = staged(&worktree, Some(worktree_head), &revision, &changes)?.id;
        state.1.assert_stored(&worktree, worktree_head)?;
        state.0.assert_stored(&main, main_head)?;
        if round % 2 == 1 {
            WorkspaceContentCache::compact_repository(&root)?;
            state.0.assert_stored(&main, main_head)?;
            state.1.assert_stored(&worktree, worktree_head)?;
        }
        last = state;
    }
    rift_history::fixture::git(&root, &["worktree", "remove", "--force", linked_name]);
    WorkspaceContentCache::compact_repository(&root)?;
    last.0.assert_stored(&main, main_head)
}

/// A write that stopped between two of its transactions leaves the head as it was. The next
/// write, of a server started anew, deletes what it left and stores its own tree.
#[test]
fn a_write_after_an_interrupted_one_stores_its_own_rows() -> TestResult {
    let tmp = tempfile::tempdir()?;
    init(tmp.path());
    let open = || -> Result<RepositoryView, Box<dyn std::error::Error>> {
        WorkspaceContentCache::default()
            .for_workspace(tmp.path())?
            .repository_view(&SymbolNamespace::Local, "moved rows")?
            .ok_or_else(|| "missing repository".into())
    };
    let paths = [ProjectPath::new("a.ts")?, ProjectPath::new("b.ts")?];
    let states = Moved::every(&paths, LARGE)?;
    let wait = crate::repository_generation::BusyWait::new(&|| false);
    let first = states.first().ok_or("a first state")?;
    let mut head = staged(&open()?, None, "start", &first.changes(&paths))?.id;
    let mut current = first;
    for (round, (left, next)) in states.iter().zip(states.iter().skip(1)).enumerate() {
        let view = open()?;
        let over = (Some(head), Some(head));
        let revision = format!("left {round}");
        let stage = view
            .stage(over, (&revision, None), 2, &wait)?
            .ok_or("the head is current")?;
        let [written, _] = left.changes(&paths);
        assert!(stage.write(&[written], &wait)?);
        drop(stage);
        current.assert_stored(&view, head)?;

        let view = open()?;
        let revision = format!("next {round}");
        let stage = view
            .stage(over, (&revision, None), 2, &wait)?
            .ok_or("the head is still current")?;
        current.assert_stored(&view, head)?;
        for change in next.changes(&paths) {
            assert!(stage.write(&[change], &wait)?);
        }
        let PublishResult::Published(published) = stage.publish(&wait, mark_ready)? else {
            return Err("the write after an interrupted one conflicted".into());
        };
        head = published.id;
        next.assert_stored(&open()?, head)?;
        current = next;
    }
    Ok(())
}

/// The path of the file whose text the next tests store in pieces.
const TEXT_PATH: &str = "large.txt";

/// The rows of a text file of `lines`, one per document of at most `document_bytes`.
fn text_rows(
    lines: &[String],
    document_bytes: usize,
) -> Result<(String, Vec<LexicalDocumentRecord>), std::num::TryFromIntError> {
    let source = lines.concat();
    let rows = crate::chunk::text_chunks(&source, document_bytes)
        .iter()
        .enumerate()
        .map(|(index, chunk)| {
            Ok(LexicalDocumentRecord {
                identity: format!("{TEXT_PATH}#{index}"),
                byte_offset: Some(i64::try_from(chunk.byte_offset())?),
                ..document(TEXT_PATH, chunk.content(), "gamma3")
            })
        })
        .collect::<Result<_, std::num::TryFromIntError>>()?;
    Ok((source, rows))
}

/// Records with their ranks and matched columns, in the order a search returns them.
type Ranked = Vec<(String, f64, FieldSet)>;

/// The searches a stored text is compared in, and the phases of each.
const TEXT_SEARCHES: [&str; 4] = ["alpha", "\"alpha gamma3\"", "edited gam", "tail5 tail8000"];
const TEXT_PHASES: [QueryPhase; 2] = [QueryPhase::Precise, QueryPhase::Broad];

/// One generation of a large text and what one table that holds its documents whole answers.
/// Each comparison of the generation reads the same answers.
struct StoredText {
    generation: i64,
    source: String,
    rows: Vec<LexicalDocumentRecord>,
    /// The answers to [`TEXT_SEARCHES`], in every phase of one after the other.
    ranked: Vec<Ranked>,
}

impl StoredText {
    fn of(
        generation: i64,
        source: String,
        rows: Vec<LexicalDocumentRecord>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let native = Native::of(&rows.iter().collect::<Vec<_>>())?;
        let mut ranked = Vec::new();
        for text in TEXT_SEARCHES {
            let query = ParsedQuery::parse(text)?;
            for phase in TEXT_PHASES {
                ranked.push(native.ranked(&query, phase, None, u32::MAX)?);
            }
        }
        Ok(Self {
            generation,
            source,
            rows,
            ranked,
        })
    }
}

/// The first bytes of the pieces `generation` stores its text in.
fn piece_offsets(
    view: &RepositoryView,
    generation: i64,
) -> Result<Vec<usize>, Box<dyn std::error::Error>> {
    let offsets = view.read("read the pieces", |db| {
        let live = live::Live::of(db, generation)?;
        db.prepare(&format!(
            "{} SELECT s.byte_offset FROM live
             JOIN repo_lexical_pieces s ON s.projection=live.lexical ORDER BY s.byte_offset",
            live.with
        ))?
        .query_map([live.key], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()
    })?;
    Ok(offsets
        .into_iter()
        .map(usize::try_from)
        .collect::<Result<_, _>>()?)
}

/// Asserts that the generation of `stored` answers as one table that holds each document
/// whole: ranks, columns and counts, the phrases that begin in one piece and end in the next,
/// and the lines a pattern is looked for in.
fn assert_text_answers(view: &RepositoryView, stored: &StoredText) -> TestResult {
    let (generation, source, rows) = (stored.generation, &stored.source, &stored.rows);
    let mut answers = stored.ranked.iter();
    for text in TEXT_SEARCHES {
        let query = ParsedQuery::parse(text)?;
        for phase in TEXT_PHASES {
            let expected = answers.next().ok_or("an answer of the table")?;
            let ranked = view.search_lexical(generation, &query, phase, None)?;
            let ranked = ranked
                .matches()
                .iter()
                .map(|found| {
                    let identity = found.identity().as_str().to_owned();
                    (identity, found.rank(), found.fields())
                })
                .collect::<Vec<_>>();
            assert_eq!(&ranked, expected, "{phase:?} {text}");
        }
    }
    for word in ["alpha", "gamma3", "edited", "tail5"] {
        let holding = rows
            .iter()
            .filter_map(|row| row.file_content.as_ref())
            .filter(|text| text.split_whitespace().any(|held| held == word))
            .count();
        let terms = BodyTerms::of(&ParsedQuery::parse(word)?);
        let counted = view.lexical_frequencies(generation, &terms)?;
        assert_eq!(
            counted.rows_holding(word),
            u64::try_from(holding)?,
            "{word}"
        );
    }

    let offsets = piece_offsets(view, generation)?;
    assert!(offsets.len() > 8, "pieces: {}", offsets.len());
    for &offset in &offsets[1..] {
        let last = source[..offset].split_whitespace().next_back();
        let first = source[offset..].split_whitespace().next();
        let (last, first) = (last.ok_or("a last word")?, first.ok_or("a first word")?);
        let query = ParsedQuery::parse(&format!("\"{last} {first}\""))?;
        let found = view.search_lexical(generation, &query, QueryPhase::Precise, None)?;
        let found = found
            .matches()
            .iter()
            .map(|hit| hit.identity().as_str().to_owned())
            .collect::<Vec<_>>();
        // A phrase lies within one document.
        let begins_document = rows
            .iter()
            .any(|row| row.byte_offset.map(usize::try_from) == Some(Ok(offset)));
        let expected = rows
            .iter()
            .filter(|row| {
                let content = row.file_content.as_deref().unwrap_or_default();
                !begins_document && content.contains(&format!("{last}\n{first} "))
            })
            .map(|row| row.identity.clone())
            .collect::<Vec<_>>();
        assert_eq!(found, expected, "{last} {first}");
        assert_eq!(found.is_empty(), begins_document, "{last} {first}");
    }

    let trigrams = ["gam", "amm", "mma", "ma7"].map(str::to_owned);
    let prefilter = rift_ranking::Prefilter::Literal(std::collections::BTreeSet::from(trigrams));
    let candidates = view.pattern_candidates(generation, &prefilter, true)?;
    let spans = candidates
        .candidates()
        .iter()
        .flat_map(crate::PatternCandidate::spans)
        .collect::<Vec<_>>();
    let mut start = 0;
    for line in source.split_inclusive('\n') {
        let end = start + u64::try_from(line.len())?;
        assert!(
            !line.contains("gamma7")
                || spans
                    .iter()
                    .any(|span| span.start <= start && end <= span.end),
            "the line at {start} is looked at"
        );
        start = end;
    }
    Ok(())
}

/// Every edit of a large text writes the pieces around it alone, and each generation answers
/// as one table that holds the documents whole, also where a phrase crosses two pieces. A
/// compaction leaves the pieces of the last generation, which are those of a new store.
fn assert_pieces_answer_as_the_whole_text(document_bytes: usize) -> TestResult {
    const LINES: usize = 12_000;
    let open = |root: &std::path::Path| -> Result<RepositoryView, Box<dyn std::error::Error>> {
        init(root);
        Ok(WorkspaceContentCache::default()
            .for_workspace(root)?
            .repository_view(&SymbolNamespace::Local, "pieces")?
            .ok_or("Git view")?)
    };
    let path = ProjectPath::new(TEXT_PATH)?;
    let tmp = tempfile::tempdir()?;
    let view = open(tmp.path())?;
    let mut lines = (0..LINES)
        .map(|index| format!("n{index} alpha gamma{} tail{index}\n", index % 11))
        .collect::<Vec<_>>();
    let mut head = None;
    let mut earlier = Vec::new();
    for step in ["new", "insert", "change", "move", "remove"] {
        let edited = format!("n{step} edited alpha tail{step}\n");
        match step {
            "insert" => lines.insert(4_000, edited),
            "change" => lines[0] = edited,
            "move" => lines[1_000..7_000].rotate_left(200),
            "remove" => drop(lines.pop()),
            _ => {}
        }
        let (source, rows) = text_rows(&lines, document_bytes)?;
        assert!(source.len() >= KEPT_SOURCE_BYTES_MIN, "a large file");
        let encoded = serde_json::to_vec(&rows)?;
        let before = stored_pieces(&view)?;
        let changes = [lexical_projection(&path, &source, &encoded)];
        let published = staged(&view, head, step, &changes)?.id;
        let written = stored_pieces(&view)? - before;
        assert!(
            step == "new" || (1..=12).contains(&written),
            "{step}: {written}"
        );
        let stored = StoredText::of(published, source, rows)?;
        assert_text_answers(&view, &stored)?;
        head = Some(published);
        earlier.push(stored);
    }
    for stored in &earlier {
        assert_text_answers(&view, stored)?;
    }

    assert!(WorkspaceContentCache::compact_repository(tmp.path())?);
    let last = earlier.pop().ok_or("a last generation")?;
    assert_text_answers(&view, &last)?;
    let other = tempfile::tempdir()?;
    let new = open(other.path())?;
    let encoded = serde_json::to_vec(&last.rows)?;
    let changes = [lexical_projection(&path, &last.source, &encoded)];
    let alone = staged(&new, None, "alone", &changes)?.id;
    assert_eq!(
        piece_offsets(&view, last.generation)?,
        piece_offsets(&new, alone)?
    );
    assert_eq!(stored_pieces(&view)?, stored_pieces(&new)?);
    Ok(())
}

#[test]
fn the_pieces_of_a_large_text_answer_as_the_whole_text_in_several_documents() -> TestResult {
    assert_pieces_answer_as_the_whole_text(100 << 10)
}

#[test]
fn the_pieces_of_a_large_text_answer_as_the_whole_text_in_one_document() -> TestResult {
    assert_pieces_answer_as_the_whole_text(1 << 20)
}

/// The pieces whose words are stored, whichever projection names them.
fn stored_pieces(view: &RepositoryView) -> Result<u32, rift_error::RiftError> {
    view.read("count stored pieces", |db| {
        db.query_row("SELECT count(*) FROM repo_lexical_piece_fts", [], |row| {
            row.get(0)
        })
    })
}

#[test]
fn replacing_most_documents_compacts_before_the_depth_limit() -> TestResult {
    let directory = tempfile::tempdir()?;
    init(directory.path());
    let view = WorkspaceContentCache::default()
        .for_workspace(directory.path())?
        .repository_view(&SymbolNamespace::Local, "edits")?
        .ok_or("repository")?;
    let path = ProjectPath::new("edited.txt")?;
    let mut head = None;
    for number in 0..=16 {
        let text = format!("version {number}");
        let bytes = serde_json::to_vec(&[document(path.as_str(), &text, "")])?;
        let change = lexical_projection(&path, &text, &bytes);
        head = Some(staged(&view, head, &text, &[change])?.id);
    }
    view.wait_for_folds();
    let documents: i64 = view.read("stored documents", |db| {
        db.query_row("SELECT count(*) FROM repo_lexical_documents", [], |row| {
            row.get(0)
        })
    })?;
    assert_eq!(documents, 1);
    let query = ParsedQuery::parse("version")?;
    assert_eq!(
        view.search_lexical(head.ok_or("head")?, &query, QueryPhase::Broad, None)?
            .matches()
            .len(),
        1
    );
    Ok(())
}

#[test]
fn prune_batch_looks_up_the_projection_and_its_references_by_key() -> TestResult {
    let db = Connection::open_in_memory()?;
    crate::repository_generation::initialize(&db)?;
    let plan = db
        .prepare(&format!("EXPLAIN QUERY PLAN {PRUNE_PROJECTION}"))?
        .query_map([64], |row| row.get::<_, String>(3))?
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    assert!(
        plan.contains("SEARCH repo_lexical_projections USING INTEGER PRIMARY KEY"),
        "{plan}"
    );
    assert!(plan.contains("repo_paths_lexical (lexical=?)"), "{plan}");
    Ok(())
}
