use std::collections::BTreeSet;
use std::error::Error;
use std::path::Path;

use rift_error::errors;
use rift_protocol::read::CommitAuthor;

use crate::lock::{LIVE_LOCK_ATTEMPTS_MAX, lock_live_checked};
use crate::{
    AnalysisFailure, CommitRecord, ContributionRecord, HeldCommit, HistoryStore, STORE_FOLDER_NAME,
    StoreLocation, UnanalyzedCommit,
};

type TestResult = Result<(), Box<dyn Error>>;

fn changed(path: &str, old: Option<&str>, new: Option<&str>) -> ContributionRecord {
    use rift_protocol::change::{ChangeIdentity, ChangeKind, ContributionChange};
    use rift_protocol::identity::{SourceAddress, SourceNamespace, SymbolAddress};
    let owner = SymbolAddress::parse("rift://symbol/rust/app/parse").expect("owner");
    let identity = |path: &str| ChangeIdentity {
        fqdn: Some(SymbolAddress::parse("rift://symbol/rust/app#parse").expect("public address")),
        source: SourceAddress::builder(
            SourceNamespace::Local,
            rift_protocol::identity::SourceTarget::Path(path.to_owned()),
        )
        .build()
        .expect("source"),
        line: None,
        binding: None,
    };
    ContributionRecord {
        before: old.map(|_| owner.clone()),
        after: new.map(|_| owner.clone()),
        change: ContributionChange {
            submodule: None,
            unreadable_file: None,
            unreadable_folder: None,
            kind: match (old, new) {
                (None, _) => ChangeKind::Added,
                (_, None) => ChangeKind::Removed,
                _ => ChangeKind::Modified,
            },
            before: old.map(|_| identity(path)),
            after: new.map(|_| identity(path)),
        },
    }
}

/// Round-trips every fixture path through the indexed production reader.
fn assert_captured(
    reads: &crate::StoreReads,
    commit: &crate::StoredCommit,
    expected: &[ContributionRecord],
) -> TestResult {
    for record in expected {
        let owner = record
            .after
            .as_ref()
            .or(record.before.as_ref())
            .ok_or("captured owner")?;
        let identity = record
            .change
            .after
            .as_ref()
            .or(record.change.before.as_ref())
            .ok_or("captured source")?;
        let rift_protocol::identity::SourceTarget::Path(path) = identity.source.target() else {
            return Err("path source".into());
        };
        assert_eq!(
            reads.contribution_changes_for(commit, owner, path)?,
            std::slice::from_ref(record)
        );
    }
    Ok(())
}

/// One commit changing `src/lib.rs`'s `parse` and moving `old.rs` to `new.rs`.
fn commit(id: &str, base: Option<&str>, time: i64, message: &str) -> CommitRecord {
    let paths = vec![
        changed("src/lib.rs", Some("aa"), Some(id)),
        changed("old.rs", Some("bb"), None),
        changed("new.rs", None, Some("bb")),
    ];
    CommitRecord {
        id: id.to_owned(),
        base: base.map(str::to_owned),
        boundary: false,
        complete: true,
        author: CommitAuthor {
            name: "Rift Fixture".to_owned(),
            email: "fixture@rift.invalid".to_owned(),
        },
        committed_at: format!("2026-01-01T00:00:{time:02}+00:00"),
        time,
        message: message.to_owned(),
        paths: vec!["src/lib.rs".into(), "old.rs".into(), "new.rs".into()],
        contributions: paths,
    }
}

/// A store at `revision` in `folder`, filled with three commits on one chain.
fn filled(folder: &Path, revision: &str) -> Result<HistoryStore, Box<dyn Error>> {
    let store = HistoryStore::open(&StoreLocation::new(folder, revision))?;
    let mut filler = store.filler()?.ok_or("the first filler takes the lock")?;
    filler.write_batch(&[
        commit("c1", None, 10, "Add lexical search\n\nThe body."),
        commit("c2", Some("c1"), 20, "Fix release notes"),
        commit("c3", Some("c2"), 30, "Fix lexical ranking"),
    ])?;
    Ok(store)
}

fn sqlite_refusal<'error>(
    error: &'error rift_error::RiftError,
    operation: &str,
) -> &'error rusqlite::Error {
    assert_eq!(error.slug(), errors::history_store::database::SLUG);
    assert_eq!(error.action(), "check the history store database and retry");
    assert_eq!(
        error
            .context()
            .find(|(key, _)| *key == "operation")
            .map(|(_, value)| value)
            .as_deref(),
        Some(operation)
    );
    let source = error
        .source()
        .expect("SQLite failure is retained")
        .downcast_ref::<rusqlite::Error>()
        .expect("original SQLite error type");
    assert!(error.message().contains(&source.to_string()));
    source
}

fn stored_row_counts(connection: &rusqlite::Connection) -> rusqlite::Result<Vec<i64>> {
    ["commits", "contribution_changes"]
        .into_iter()
        .map(|table| {
            connection.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
        })
        .collect()
}

/// The commit `id` on `c3`, whose analysis failed for a reason that can pass.
fn unanalyzed(id: &str, facts: Option<CommitRecord>) -> UnanalyzedCommit {
    UnanalyzedCommit {
        id: id.to_owned(),
        base: Some("c3".to_owned()),
        boundary: false,
        failure: AnalysisFailure {
            reason: "an object is missing".to_owned(),
            lasting: false,
        },
        facts,
    }
}

/// The store names an unanalyzed commit with its reason, finds it by message where its facts
/// are known, and forgets the reason once the commit is analyzed or trimmed.
#[test]
fn an_unanalyzed_commit_holds_its_reason_until_it_is_analyzed_or_trimmed() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let mut filler = store.filler()?.ok_or("no other filler runs")?;
    let facts = CommitRecord {
        complete: false,
        contributions: Vec::new(),
        ..commit("c4", Some("c3"), 40, "Unreadable parser")
    };
    let failed = [unanalyzed("c4", Some(facts)), unanalyzed("c5", None)];
    let expected = HeldCommit {
        base: Some("c3".to_owned()),
        boundary: false,
        failure: Some(failed[0].failure.clone()),
    };

    filler.write_unanalyzed(&failed)?;

    let reads = store.reader().connect()?;
    let held = reads.held()?;
    assert_eq!(held.len(), 5);
    assert_eq!(held["c3"].failure, None);
    for id in ["c4", "c5"] {
        assert_eq!(held[id], expected);
        assert_eq!(reads.unanalyzed(id)?.as_ref(), Some(&expected));
    }
    assert_eq!(reads.unanalyzed("c3")?, None);
    assert_eq!(reads.search_messages("Unreadable")?, ["c4"]);
    assert!(!reads.commit("c4")?.ok_or("c4 has its facts")?.complete);
    assert!(reads.commit("c5")?.is_none(), "no fact is known of c5");

    filler.write_batch(&[commit("c4", Some("c3"), 40, "Readable parser")])?;
    assert_eq!(reads.unanalyzed("c4")?, None);
    assert_eq!(reads.held()?["c4"].failure, None);
    assert!(reads.search_messages("Unreadable")?.is_empty());

    filler.trim(&["c3".to_owned()].into_iter().collect())?;
    assert_eq!(reads.held()?.into_keys().collect::<Vec<_>>(), ["c3"]);
    Ok(())
}

/// A sync that analyzes every commit again and finds an object gone takes nothing from the
/// comparison the store holds.
#[test]
fn a_later_failure_keeps_the_comparison_the_store_holds() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let mut filler = store.filler()?.ok_or("no other filler runs")?;
    let analyzed = commit("c4", Some("c3"), 40, "Readable parser");
    filler.write_batch(std::slice::from_ref(&analyzed))?;

    filler.write_unanalyzed(&[unanalyzed("c4", None)])?;

    let reads = store.reader().connect()?;
    assert_eq!(reads.unanalyzed("c4")?, None);
    let held = reads.commit("c4")?.ok_or("c4 stays")?;
    assert_captured(&reads, &held, &analyzed.contributions)?;
    Ok(())
}

#[test]
fn missing_store_tables_retain_each_read_operation_and_sqlite_source() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let reads = store.reader().connect()?;
    let head = reads.commit("c3")?.ok_or("c3 is held")?;
    let mut filler = store.filler()?.ok_or("no other filler runs")?;
    filler
        .connection()
        .execute_batch("DROP TABLE contribution_changes")?;
    let error = reads
        .contribution_changes_for(
            &head,
            &rift_protocol::identity::SymbolAddress::parse("rift://symbol/rust/app/parse")?,
            "src/lib.rs",
        )
        .expect_err("missing table");
    assert_eq!(
        sqlite_refusal(&error, "read contribution changes").to_string(),
        "no such table: contribution_changes"
    );
    filler.connection().execute_batch("DROP TABLE commits")?;
    for (error, operation) in [
        (
            reads.commit("c3").expect_err("missing table"),
            "read commit",
        ),
        (
            reads.chain_head().expect_err("missing table"),
            "read chain head",
        ),
        (
            reads.held().expect_err("missing table"),
            "read held commits",
        ),
        (
            filler
                .write_batch(&[commit("c4", Some("c3"), 40, "New commit")])
                .expect_err("missing table"),
            "read held commit",
        ),
        (
            filler.trim(&BTreeSet::new()).expect_err("missing table"),
            "read held commits",
        ),
    ] {
        assert_eq!(
            sqlite_refusal(&error, operation).to_string(),
            "no such table: commits"
        );
    }
    Ok(())
}

#[test]
fn invalid_stored_column_retains_conversion_error_for_commit_and_held_reads() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let filler = store.filler()?.ok_or("no other filler runs")?;
    filler
        .connection()
        .execute("UPDATE commits SET boundary = x'00' WHERE id = 'c2'", [])?;
    let reads = store.reader().connect()?;
    for (error, operation) in [
        (
            reads.commit("c2").expect_err("blob is not a boolean"),
            "read commit",
        ),
        (
            reads.held().expect_err("blob is not a boolean"),
            "read held commits",
        ),
        (
            filler.held().expect_err("blob is not a boolean"),
            "read held commits",
        ),
    ] {
        assert!(
            matches!(sqlite_refusal(&error, operation), rusqlite::Error::InvalidColumnType(_, name, rusqlite::types::Type::Blob) if name == "boundary")
        );
    }
    assert!(
        reads.commit("c1")?.is_some(),
        "other stored rows remain readable"
    );
    Ok(())
}

#[test]
fn refused_child_writes_roll_back_prior_commits_and_message_index_entries() -> TestResult {
    {
        let (table, operation) = ("contribution_changes", "write contribution change");
        let folder = tempfile::tempdir()?;
        let store = filled(folder.path(), "aa")?;
        let mut filler = store.filler()?.ok_or("no other filler runs")?;
        let before = stored_row_counts(filler.connection())?;
        filler.connection().execute_batch(&format!(
            "CREATE TRIGGER refuse_child BEFORE INSERT ON {table}
             WHEN NEW.commit_row = (SELECT row FROM commits WHERE id = 'c5')
             BEGIN SELECT RAISE(ABORT, 'refused child write'); END;"
        ))?;
        let error = filler
            .write_batch(&[
                commit("c4", Some("c3"), 40, "Unpublished fourth"),
                commit("c5", Some("c4"), 50, "Unpublished fifth"),
            ])
            .expect_err("second commit child write is refused");
        let source = sqlite_refusal(&error, operation);
        assert!(
            matches!(source, rusqlite::Error::SqliteFailure(_, Some(message)) if message == "refused child write")
        );
        assert_eq!(stored_row_counts(filler.connection())?, before);
        filler.check_message_index()?;
        let reads = store.reader().connect()?;
        assert!(reads.commit("c4")?.is_none());
        assert!(reads.commit("c5")?.is_none());
        assert!(reads.search_messages("Unpublished")?.is_empty());
        assert_eq!(reads.search_messages("lexical")?, ["c3", "c1"]);
    }
    Ok(())
}

#[test]
fn refused_child_deletes_roll_back_trim_and_commit_replacement() -> TestResult {
    {
        let table = "contribution_changes";
        let folder = tempfile::tempdir()?;
        let store = filled(folder.path(), "aa")?;
        let mut filler = store.filler()?.ok_or("no other filler runs")?;
        let before = stored_row_counts(filler.connection())?;
        filler.connection().execute_batch(&format!(
            "CREATE TRIGGER refuse_child BEFORE DELETE ON {table}
             WHEN OLD.commit_row = (SELECT row FROM commits WHERE id = 'c2')
             BEGIN SELECT RAISE(ABORT, 'refused child delete'); END;"
        ))?;
        let trim = filler
            .trim(&BTreeSet::new())
            .expect_err("child delete is refused");
        assert_eq!(
            sqlite_refusal(&trim, "delete commit rows").to_string(),
            "refused child delete"
        );
        assert_eq!(stored_row_counts(filler.connection())?, before);
        filler.check_message_index()?;

        let replace = filler
            .write_batch(&[commit("c2", Some("c1"), 20, "Replacement")])
            .expect_err("replacement child delete is refused");
        assert_eq!(
            sqlite_refusal(&replace, "delete commit rows").to_string(),
            "refused child delete"
        );
        assert_eq!(stored_row_counts(filler.connection())?, before);
        filler.check_message_index()?;
        let reads = store.reader().connect()?;
        assert_eq!(reads.search_messages("release")?, ["c2"]);
        assert!(reads.search_messages("Replacement")?.is_empty());
    }
    Ok(())
}

#[test]
fn missing_message_index_refuses_batch_and_trim_without_changing_rows() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let mut filler = store.filler()?.ok_or("no other filler runs")?;
    let before = stored_row_counts(filler.connection())?;
    filler
        .connection()
        .execute_batch("DROP TABLE commit_text")?;
    let write = filler
        .write_batch(&[commit("c4", Some("c3"), 40, "New commit")])
        .expect_err("message index is absent");
    assert_eq!(
        sqlite_refusal(&write, "index commit message").to_string(),
        "no such table: commit_text"
    );
    assert_eq!(stored_row_counts(filler.connection())?, before);
    let trim = filler
        .trim(&BTreeSet::new())
        .expect_err("message index is absent");
    assert_eq!(
        sqlite_refusal(&trim, "delete message index entry").to_string(),
        "no such table: commit_text"
    );
    assert_eq!(stored_row_counts(filler.connection())?, before);
    Ok(())
}

#[test]
fn incompatible_history_table_is_rebuilt_and_accepts_contributions() -> TestResult {
    let folder = tempfile::tempdir()?;
    let location = StoreLocation::new(folder.path(), "aa");
    std::fs::create_dir_all(location.folder())?;
    let connection = rusqlite::Connection::open(location.database())?;
    connection.execute_batch("CREATE TABLE contribution_changes(unrelated TEXT)")?;
    drop(connection);
    let store = HistoryStore::open(&location)?;
    let record = commit("rebuilt", None, 1, "rebuild history");
    store
        .filler()?
        .ok_or("filler")?
        .write_batch(std::slice::from_ref(&record))?;
    let reads = store.reader().connect()?;
    let held = reads.commit("rebuilt")?.ok_or("rebuilt commit")?;
    assert_captured(&reads, &held, &record.contributions)?;
    Ok(())
}

#[test]
fn a_reader_answers_commits_declarations_renames_and_message_terms() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let reads = store.reader().connect()?;

    let head = reads.commit("c3")?.ok_or("c3 is held")?;
    assert_eq!(head.base.as_deref(), Some("c2"));
    assert!(!head.boundary);
    assert_eq!(head.author.name, "Rift Fixture");
    assert_eq!(head.author.email, "fixture@rift.invalid");
    assert_eq!(head.summary(), Some("Fix lexical ranking"));
    assert_captured(
        &reads,
        &head,
        &commit("c3", Some("c2"), 30, "Fix lexical ranking").contributions,
    )?;
    assert!(reads.commit("absent")?.is_none());

    let root = reads.commit("c1")?.ok_or("c1 is held")?;
    assert_eq!(root.message, "Add lexical search\n\nThe body.");
    assert_eq!(root.summary(), Some("Add lexical search"));

    assert_eq!(reads.search_messages("lexical")?, ["c3", "c1"]);
    assert_eq!(reads.search_messages("release")?, ["c2"]);
    assert_eq!(reads.chain_head()?.as_deref(), Some("c3"));
    Ok(())
}

#[test]
fn changed_paths_answer_every_path_in_order() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let reads = store.reader().connect()?;
    let commit = reads.commit("c2")?.ok_or("c2 is held")?;

    assert_eq!(
        reads.changed_paths(&commit)?,
        ["new.rs", "old.rs", "src/lib.rs"]
    );
    Ok(())
}

#[test]
fn changed_declarations_are_selected_by_owner_and_path() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = HistoryStore::open(&StoreLocation::new(folder.path(), "aa"))?;
    let mut filler = store.filler()?.ok_or("the first filler takes the lock")?;
    let mut record = commit("c1", None, 10, "Change three");
    record.contributions = ["src/lib.rs", "a.rs", "b.rs"]
        .map(|path| changed(path, Some("a"), Some("b")))
        .to_vec();
    filler.write_batch(&[record])?;
    let reads = store.reader().connect()?;
    let commit = reads.commit("c1")?.ok_or("c1 is held")?;
    let records = reads.contribution_changes_for(
        &commit,
        &rift_protocol::identity::SymbolAddress::parse("rift://symbol/rust/app/parse")?,
        "src/lib.rs",
    )?;
    assert_eq!(records, vec![changed("src/lib.rs", Some("a"), Some("b"))]);
    let everywhere = reads.contribution_changes_of(
        &commit,
        &rift_protocol::identity::SymbolAddress::parse("rift://symbol/rust/app/parse")?,
    )?;
    assert_eq!(
        everywhere,
        ["src/lib.rs", "a.rs", "b.rs"].map(|path| changed(path, Some("a"), Some("b")))
    );
    Ok(())
}

#[test]
fn a_filler_reports_what_it_holds_and_replaces_a_commit_held_under_another_base() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let mut filler = store.filler()?.ok_or("no other filler runs")?;
    let held = filler.held()?;
    assert_eq!(held.len(), 3);
    assert_eq!(held["c2"].base.as_deref(), Some("c1"));

    let mut replaced = commit("c2", None, 20, "Fix release notes again");
    replaced.boundary = true;
    filler.write_batch(&[replaced])?;

    let held = filler.held()?;
    assert_eq!(held.len(), 3);
    assert_eq!(held["c2"].base, None);
    assert!(held["c2"].boundary);
    let reads = store.reader().connect()?;
    assert_eq!(reads.search_messages("again")?, ["c2"]);
    filler.check_message_index()?;
    Ok(())
}

#[test]
fn trim_keeps_the_window_union_and_the_message_index_stays_valid() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let mut filler = store.filler()?.ok_or("no other filler runs")?;
    let keep: BTreeSet<String> = ["c2".to_owned(), "c3".to_owned()].into_iter().collect();

    assert_eq!(filler.trim(&keep)?, 1);
    assert_eq!(filler.trim(&keep)?, 0, "a second trim deletes nothing");

    let reads = store.reader().connect()?;
    assert_eq!(reads.search_messages("lexical")?, ["c3"]);
    assert!(reads.commit("c1")?.is_none());
    filler.check_message_index()?;
    let rows: i64 =
        filler
            .connection()
            .query_row("SELECT COUNT(*) FROM contribution_changes", [], |row| {
                row.get(0)
            })?;
    assert_eq!(rows, 6);
    Ok(())
}

#[test]
fn a_delete_without_the_index_command_fails_the_integrity_check() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let filler = store.filler()?.ok_or("no other filler runs")?;

    filler
        .connection()
        .execute("DELETE FROM commits WHERE id = 'c1'", [])?;

    let refused = filler
        .check_message_index()
        .expect_err("the index names a row the table no longer holds");
    assert_eq!(refused.slug(), errors::history_store::database::SLUG);
    Ok(())
}

#[test]
fn a_second_filler_is_refused_while_readers_read() -> TestResult {
    let folder = tempfile::tempdir()?;
    let location = StoreLocation::new(folder.path(), "aa");
    let first = filled(folder.path(), "aa")?;
    let _filler = first.filler()?.ok_or("the first filler takes the lock")?;

    let second = HistoryStore::open(&location)?;
    assert!(second.filler()?.is_none(), "one filler at a time");
    let reads = second.reader().connect()?;
    assert_eq!(reads.search_messages("fix")?.len(), 2);
    let refused = reads.connection().execute("DELETE FROM commits", []);
    assert!(refused.is_err(), "a read connection writes nothing");
    Ok(())
}

#[test]
fn sweep_deletes_only_revisions_no_live_server_holds() -> TestResult {
    let folder = tempfile::tempdir()?;
    let rift = folder.path().join(STORE_FOLDER_NAME);
    let held = HistoryStore::open(&StoreLocation::new(folder.path(), "bb"))?;
    drop(filled(folder.path(), "aa")?);
    let current = HistoryStore::open(&StoreLocation::new(folder.path(), "cc"))?;

    let swept = current.sweep()?;
    assert_eq!(swept.deleted(), ["aa"]);
    assert!(swept.failures().is_empty());
    assert!(!rift.join("store-aa.db").exists());
    assert!(!rift.join("store-aa.live.lock").exists());
    assert!(rift.join("store-bb.db").exists());

    drop(held);
    assert_eq!(current.sweep()?.deleted(), ["bb"]);
    assert!(rift.join("store-cc.db").exists());
    assert!(current.sweep()?.deleted().is_empty());
    Ok(())
}

#[test]
fn an_opener_whose_lock_file_was_replaced_locks_the_new_file() -> TestResult {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("store-aa.live.lock");
    let mut replaced = false;

    let locked = lock_live_checked(&path, &mut |attempt| {
        if attempt == 0 {
            std::fs::remove_file(&path).expect("the sweeper deletes the lock file");
            std::fs::write(&path, b"").expect("a new opener creates it again");
            replaced = true;
        }
    });

    assert!(replaced);
    let locked = locked?;
    let exclusive = crate::lock::open_lock(&path)?;
    assert!(
        exclusive.try_lock().is_err(),
        "the shared lock is on the file the path names now"
    );
    drop(locked);
    Ok(())
}

#[test]
fn an_opener_refuses_a_lock_file_replaced_on_every_attempt() -> TestResult {
    let folder = tempfile::tempdir()?;
    let path = folder.path().join("store-aa.live.lock");
    let mut attempts = 0;

    let refused = lock_live_checked(&path, &mut |_| {
        attempts += 1;
        std::fs::remove_file(&path).expect("the sweeper deletes the lock file");
        std::fs::write(&path, b"").expect("a new opener creates it again");
    })
    .expect_err("the path never names the locked file");

    assert_eq!(attempts, LIVE_LOCK_ATTEMPTS_MAX);
    assert_eq!(refused.slug(), errors::history_store::lock_unstable::SLUG);
    assert!(
        refused
            .context()
            .any(|(key, value)| key == "attempts" && value == LIVE_LOCK_ATTEMPTS_MAX.to_string())
    );
    assert!(
        std::error::Error::source(&refused).is_none(),
        "no filesystem call failed, so no cause rides the chain"
    );
    let rendered = refused.to_string();
    assert!(
        rendered.contains("history store live lock changed"),
        "{rendered}"
    );
    assert!(
        rendered.contains(&format!("during {LIVE_LOCK_ATTEMPTS_MAX} attempts")),
        "{rendered}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_read_only_shared_history_folder_returns_the_typed_error() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let checkout = tempfile::tempdir()?;
    let git = checkout.path().join(".git");
    let worktree_state = checkout.path().join(".rift");
    std::fs::create_dir_all(&git)?;
    std::fs::create_dir_all(&worktree_state)?;
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o555))?;
    let location = StoreLocation::repository(&git, "aa");
    let opened = HistoryStore::open(&location);
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755))?;

    let refused = opened.expect_err("the shared history folder must accept the store");
    assert_eq!(refused.slug(), errors::history_store::folder::SLUG);
    let cause = std::error::Error::source(&refused)
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .ok_or("the refusal is the folder's")?;
    assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
    assert_eq!(std::fs::read_dir(&worktree_state)?.count(), 0);
    Ok(())
}

#[test]
fn a_store_folder_below_a_file_returns_the_typed_error() -> TestResult {
    let checkout = tempfile::tempdir()?;
    // A linked worktree's `.git` is a file, so no folder can be created below it.
    let git = checkout.path().join(".git");
    std::fs::write(&git, b"gitdir: elsewhere\n")?;
    let worktree_state = checkout.path().join(".rift");
    let location = StoreLocation::new(&git, "aa");

    let refused = HistoryStore::open(&location).expect_err("no folder is created below a file");
    assert_eq!(refused.slug(), errors::history_store::folder::SLUG);

    let cause = std::error::Error::source(&refused)
        .and_then(|source| source.downcast_ref::<std::io::Error>())
        .ok_or("the refusal is the folder's")?;
    assert_ne!(cause.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(
        std::error::Error::source(&refused).is_some(),
        "the filesystem's report rides the cause chain"
    );
    assert!(
        !worktree_state.exists(),
        "the refused store creates no worktree state"
    );
    Ok(())
}

#[test]
fn sweep_reports_a_live_lock_it_cannot_open_and_sweeps_the_rest() -> TestResult {
    let folder = tempfile::tempdir()?;
    let rift = folder.path().join(STORE_FOLDER_NAME);
    drop(filled(folder.path(), "aa")?);
    // A folder where the lock file goes opens as no file on any platform.
    std::fs::create_dir_all(rift.join("store-zz.live.lock"))?;
    let current = HistoryStore::open(&StoreLocation::new(folder.path(), "cc"))?;

    let swept = current.sweep()?;

    assert_eq!(swept.deleted(), ["aa"], "the rest of the folder is swept");
    let [failure] = swept.failures() else {
        panic!("one lock the sweep cannot open: {:?}", swept.failures());
    };
    assert!(std::error::Error::source(failure).is_some());
    let rendered = failure.to_string();
    assert!(rendered.contains("open swept live lock"), "{rendered}");
    assert!(rendered.contains("store-zz.live.lock"), "{rendered}");
    assert!(rift.join("store-zz.live.lock").is_dir());
    Ok(())
}

#[test]
fn sweep_reports_a_file_it_cannot_delete_and_keeps_the_revisions_live_lock() -> TestResult {
    let folder = tempfile::tempdir()?;
    let rift = folder.path().join(STORE_FOLDER_NAME);
    std::fs::create_dir_all(rift.join("store-aa.db"))?;
    std::fs::write(rift.join("store-aa.db/held"), b"")?;
    std::fs::write(rift.join("store-aa.live.lock"), b"")?;
    let current = HistoryStore::open(&StoreLocation::new(folder.path(), "cc"))?;

    let swept = current.sweep()?;

    assert!(swept.deleted().is_empty());
    assert_eq!(swept.failures().len(), 1, "one refused deletion");
    let failure = &swept.failures()[0];
    assert!(std::error::Error::source(failure).is_some());
    let rendered = failure.to_string();
    assert!(rendered.contains("delete swept store file"), "{rendered}");
    assert!(
        rift.join("store-aa.live.lock").exists(),
        "the live lock stays while another file of the revision does"
    );
    assert_eq!(
        current.sweep()?.failures().len(),
        1,
        "a later sweep finds the revision again"
    );
    Ok(())
}

#[test]
fn a_store_error_names_its_operation_and_the_drivers_text() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "aa")?;
    let reads = store.reader().connect()?;

    let refused = reads
        .search_messages("\"unbalanced")
        .expect_err("a malformed full-text query refuses");

    let rendered = refused.to_string();
    assert!(rendered.contains("search commit messages"), "{rendered}");
    assert!(
        std::error::Error::source(&refused).is_some(),
        "the driver's error rides the cause chain"
    );
    Ok(())
}

/// The count of the histogram series `name` with `labels` that `recorder` holds.
fn recorded(recorder: &rift_tracing::ScopedRecorder, name: &str, labels: &[(&str, &str)]) -> u64 {
    match recorder
        .metrics()
        .find(name, labels)
        .map(rift_tracing::MetricSeries::value)
    {
        Some(rift_tracing::SeriesValue::Buckets { count, .. }) => *count,
        _ => 0,
    }
}

/// The fields of every closed `lock.wait` span `records` hold, parsed.
fn closed_waits(
    records: &[rift_tracing::LogRecord],
) -> Result<Vec<serde_json::Value>, serde_json::Error> {
    records
        .iter()
        .filter(|record| {
            record.message() == "lock.wait" && record.fields().contains("\"span\":\"closed\"")
        })
        .map(|record| serde_json::from_str(record.fields()))
        .collect()
}

const SHARED_LIVE: [(&str, &str); 2] = [("lock.name", "history.live"), ("lock.mode", "shared")];

#[test]
fn an_open_store_records_its_live_lock_wait_and_holds_it_until_dropped() -> TestResult {
    let folder = tempfile::tempdir()?;
    let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let store = HistoryStore::open(&StoreLocation::new(folder.path(), "aa"))?;

    assert_eq!(
        recorded(&recorder, "lock.wait.duration", &SHARED_LIVE),
        1,
        "one acquisition"
    );
    assert_eq!(
        recorded(&recorder, "lock.held.duration", &SHARED_LIVE),
        0,
        "the store still holds the lock"
    );
    drop(store);
    assert_eq!(recorded(&recorder, "lock.held.duration", &SHARED_LIVE), 1);
    Ok(())
}

#[test]
fn a_refused_filler_records_the_refusal_and_names_the_holder() -> TestResult {
    let folder = tempfile::tempdir()?;
    let location = StoreLocation::new(folder.path(), "aa");
    let first = HistoryStore::open(&location)?;
    let second = HistoryStore::open(&location)?;
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let filler = rift_tracing::traced!(component = "history", operation = "history.fill", {
        first.filler()
    })?
    .ok_or("the first filler takes the lock")?;

    assert!(second.filler()?.is_none(), "one filler at a time");
    let refused = [
        ("lock.name", "history.fill"),
        ("lock.mode", "exclusive"),
        ("error.type", "refused"),
    ];
    assert_eq!(recorded(&recorder, "lock.wait.duration", &refused), 1);
    drop(filler);
    let held = [("lock.name", "history.fill"), ("lock.mode", "exclusive")];
    assert_eq!(recorded(&recorder, "lock.held.duration", &held), 1);
    drop(recorder);

    let waits = closed_waits(&drain.queued_records())?;
    assert_eq!(waits.len(), 1, "only the refused attempt opens a wait span");
    assert_eq!(waits[0]["lock.name"], "history.fill");
    assert_eq!(waits[0]["outcome"], "refused");
    assert_eq!(
        waits[0]["holder"], "history.fill",
        "the operation that took the lock holds it"
    );
    Ok(())
}

/// The holds a server keeps while it runs, its shared live lock and its fill lock, are
/// listed lifelong in the table of operations in flight, and neither keeps the operation
/// that took it in flight.
#[test]
fn a_servers_live_and_fill_holds_are_listed_lifelong() -> TestResult {
    let folder = tempfile::tempdir()?;
    let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
    let store = rift_tracing::traced!(component = "history", operation = "history.open", {
        HistoryStore::open(&StoreLocation::new(folder.path(), "aa"))
    })?;
    let filler = rift_tracing::traced!(component = "history", operation = "history.fill", {
        store.filler()
    })?
    .ok_or("the first filler takes the lock")?;
    rift_tracing::publish_in_flight("stop");
    drop(filler);
    drop(store);
    drop(recorder);

    let records = drain.queued_records();
    let published = records
        .iter()
        .find(|record| record.message() == "operations in flight")
        .ok_or("the table was published")?;
    let fields: serde_json::Value = serde_json::from_str(published.fields())?;
    let listed: Vec<serde_json::Value> =
        serde_json::from_str(fields["operations"].as_str().ok_or("operations is text")?)?;
    assert_eq!(listed.len(), 2, "the two holds alone: {listed:?}");
    for (lock, parent) in [
        ("history.live", "history.open"),
        ("history.fill", "history.fill"),
    ] {
        let hold = listed
            .iter()
            .find(|entry| entry["lock.name"] == lock)
            .ok_or(lock)?;
        assert_eq!(hold["kind"], "held", "{lock}");
        assert_eq!(hold["lifelong"], true, "{lock}");
        assert_eq!(hold["parent"], parent, "{lock}");
    }
    Ok(())
}

#[test]
fn a_sweep_records_the_live_lock_it_skips_and_the_one_it_takes() -> TestResult {
    let folder = tempfile::tempdir()?;
    let held = HistoryStore::open(&StoreLocation::new(folder.path(), "bb"))?;
    drop(HistoryStore::open(&StoreLocation::new(
        folder.path(),
        "aa",
    ))?);
    let current = HistoryStore::open(&StoreLocation::new(folder.path(), "cc"))?;
    let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;

    assert_eq!(current.sweep()?.deleted(), ["aa"]);

    let exclusive = [("lock.name", "history.live"), ("lock.mode", "exclusive")];
    let skipped = [
        ("lock.name", "history.live"),
        ("lock.mode", "exclusive"),
        ("error.type", "refused"),
    ];
    assert_eq!(
        recorded(&recorder, "lock.wait.duration", &skipped),
        1,
        "bb is held"
    );
    assert_eq!(
        recorded(&recorder, "lock.wait.duration", &exclusive),
        1,
        "aa is taken"
    );
    assert_eq!(recorded(&recorder, "lock.held.duration", &exclusive), 1);
    drop(held);
    Ok(())
}

#[test]
fn a_written_batch_records_its_write_lock_wait_commit_and_transaction() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = HistoryStore::open(&StoreLocation::new(folder.path(), "aa"))?;
    let mut filler = store.filler()?.ok_or("no other filler runs")?;
    let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;

    filler.write_batch(&[commit("c1", None, 10, "Add lexical search")])?;
    assert_eq!(filler.trim(&BTreeSet::new())?, 1);

    let history = [("db.namespace", "history")];
    assert_eq!(
        recorded(&recorder, "sqlite.write_lock.wait.duration", &history),
        2
    );
    assert_eq!(recorded(&recorder, "sqlite.commit.duration", &history), 2);
    let committed = [
        ("db.namespace", "history"),
        ("sqlite.transaction.result", "commit"),
    ];
    assert_eq!(
        recorded(&recorder, "sqlite.transaction.duration", &committed),
        2
    );
    Ok(())
}

#[test]
fn a_failed_batch_records_a_rolled_back_transaction() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = HistoryStore::open(&StoreLocation::new(folder.path(), "aa"))?;
    let mut filler = store.filler()?.ok_or("no other filler runs")?;
    filler
        .connection()
        .execute_batch("DROP TABLE contribution_changes")?;
    let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;

    filler
        .write_batch(&[commit("c1", None, 10, "Add lexical search")])
        .expect_err("a batch whose table is gone writes nothing");

    let rolled_back = [
        ("db.namespace", "history"),
        ("sqlite.transaction.result", "rollback"),
    ];
    assert_eq!(
        recorded(&recorder, "sqlite.transaction.duration", &rolled_back),
        1
    );
    let history = [("db.namespace", "history")];
    assert_eq!(recorded(&recorder, "sqlite.commit.duration", &history), 0);
    Ok(())
}

#[test]
fn a_batch_whose_commit_fails_rolls_back_and_names_the_commit() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = HistoryStore::open(&StoreLocation::new(folder.path(), "aa"))?;
    let mut filler = store.filler()?.ok_or("no other filler runs")?;
    // A deferred foreign key is checked at `COMMIT`, so every statement of the batch
    // succeeds and only the commit fails.
    filler.connection().execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         CREATE TABLE child(parent INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TRIGGER orphan AFTER INSERT ON commits BEGIN INSERT INTO child VALUES (1); END;",
    )?;
    let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;

    let error = filler
        .write_batch(&[commit("c1", None, 10, "Add lexical search")])
        .expect_err("the deferred foreign key refuses the commit");

    let source = sqlite_refusal(&error, "commit batch");
    assert_eq!(
        source.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
    assert_eq!(
        stored_row_counts(filler.connection())?,
        [0, 0],
        "the failed commit wrote nothing"
    );
    let rolled_back = [
        ("db.namespace", "history"),
        ("sqlite.transaction.result", "rollback"),
    ];
    assert_eq!(
        recorded(&recorder, "sqlite.transaction.duration", &rolled_back),
        1
    );
    Ok(())
}

#[test]
fn a_batch_refused_the_write_lock_records_the_busy_code() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = HistoryStore::open(&StoreLocation::new(folder.path(), "aa"))?;
    let mut filler = store.filler()?.ok_or("no other filler runs")?;
    let other = rusqlite::Connection::open(store.location().database())?;
    other.execute_batch("BEGIN IMMEDIATE")?;
    let (recorder, _drain) = rift_tracing::ScopedRecorder::builder().install()?;

    filler
        .write_batch(&[commit("c1", None, 10, "Add lexical search")])
        .expect_err("another connection keeps the write lock past the busy timeout");
    other.execute_batch("ROLLBACK")?;

    let busy = [("db.namespace", "history"), ("error.type", "5")];
    assert_eq!(
        recorded(&recorder, "sqlite.write_lock.wait.duration", &busy),
        1
    );
    assert!(
        recorder
            .metrics()
            .series()
            .iter()
            .all(|series| series.name() != "sqlite.transaction.duration"),
        "no transaction began"
    );
    Ok(())
}

#[test]
fn repository_scopes_share_the_database_and_isolate_history_search_trim_and_sweep() -> TestResult {
    let root = tempfile::tempdir()?;
    let one = StoreLocation::repository(root.path(), "one");
    let two = StoreLocation::repository(root.path(), "two");
    let legacy = StoreLocation::new(root.path(), "old");
    let old = filled(root.path(), "old")?;
    drop(old);
    assert!(!one.has_scope()?);
    let first = HistoryStore::open(&one)?;
    assert!(!two.has_scope()?);
    let second = HistoryStore::open(&two)?;
    assert_eq!(one.database(), two.database());
    assert!(one.has_scope()? && two.has_scope()?);
    let connection = rusqlite::Connection::open(one.database())?;
    connection
        .execute_batch("CREATE TABLE unrelated(value); INSERT INTO unrelated VALUES('keep')")?;
    let mut writer = first.filler()?.ok_or("first writer")?;
    let mut other_writer = second.filler()?.ok_or("other writer")?;
    let mut foreign = commit("same", None, 50, "foreign needle");
    foreign.paths = vec!["foreign.rs".into()];
    foreign.contributions = vec![changed("foreign.rs", None, Some("blob"))];
    other_writer.write_batch(&[foreign])?;
    writer.write_batch(&[
        commit("same", None, 10, "needle first"),
        commit("next", Some("same"), 20, "needle next"),
    ])?;
    writer.check_message_index()?;
    other_writer.check_message_index()?;
    let read = first.reader().connect()?;
    assert_eq!(read.search_messages("needle")?, ["next", "same"]);
    assert!(read.search_messages("foreign")?.is_empty());
    assert_eq!(read.chain_head()?.as_deref(), Some("next"));
    let other = second.reader();
    let other_read = other.connect()?;
    assert_eq!(other_read.search_messages("needle")?, ["same"]);
    assert_eq!(other_read.chain_head()?.as_deref(), Some("same"));
    let commit = other_read.commit("same")?.ok_or("foreign commit")?;
    assert_eq!(other_read.changed_paths(&commit)?, ["foreign.rs"]);
    assert_eq!(writer.trim(&BTreeSet::from(["same".into()]))?, 1);
    assert_eq!(other_read.held()?.len(), 1);
    drop(second);
    drop(other);
    drop(other_writer);
    assert!(
        first.sweep()?.deleted().is_empty(),
        "the reader holds its scope live"
    );
    drop(other_read);
    assert_eq!(first.sweep()?.deleted(), ["two"]);
    assert!(!two.has_scope()?);
    assert!(one.has_scope()?);
    assert!(legacy.database().is_file());
    assert_eq!(
        connection.query_row("SELECT value FROM unrelated", [], |row| row
            .get::<_, String>(0))?,
        "keep"
    );
    assert_eq!(read.search_messages("needle")?, ["same"]);
    Ok(())
}

#[test]
fn concurrent_repository_openers_initialize_wal_and_their_history_scopes() -> TestResult {
    let repo = tempfile::tempdir()?;
    let barrier = std::sync::Barrier::new(6);
    let scopes = std::thread::scope(|threads| {
        (0..6)
            .map(|index| {
                let location = StoreLocation::repository(repo.path(), &format!("scope-{index}"));
                let barrier = &barrier;
                threads.spawn(move || {
                    barrier.wait();
                    HistoryStore::open(&location)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|thread| thread.join().expect("scope opener"))
            .collect::<Result<Vec<_>, _>>()
    })?;
    for active in &scopes {
        assert!(active.location().has_scope()?);
        assert!(active.sweep()?.deleted().is_empty());
    }
    Ok(())
}

#[test]
fn a_stale_store_is_rebuilt_and_contribution_bindings_round_trip() -> TestResult {
    let folder = tempfile::tempdir()?;
    let location = StoreLocation::new(folder.path(), "aa");
    std::fs::create_dir_all(location.folder())?;
    let connection = rusqlite::Connection::open(location.database())?;
    connection.execute_batch("CREATE TABLE commits(row INTEGER PRIMARY KEY)")?;
    drop(connection);
    let store = HistoryStore::open(&location)?;
    let mut record = commit("captured", None, 1, "capture binding");
    let binding = rift_protocol::symbol_read::SymbolBinding::new(
        std::collections::BTreeMap::from([("build".to_owned(), "selected".to_owned())]),
    )?;
    record.contributions[0]
        .change
        .after
        .as_mut()
        .ok_or("after identity")?
        .binding = Some(binding);
    store
        .filler()?
        .ok_or("filler")?
        .write_batch(std::slice::from_ref(&record))?;
    let reads = store.reader().connect()?;
    let captured = reads.commit("captured")?.ok_or("captured commit")?;
    assert_captured(&reads, &captured, &record.contributions)?;
    Ok(())
}

#[test]
fn indexed_changes_keep_distinct_owners_after_ownerless_and_repeated_rows() -> TestResult {
    use rift_protocol::identity::SymbolAddress;
    let folder = tempfile::tempdir()?;
    let store = HistoryStore::open(&StoreLocation::new(folder.path(), "indexed"))?;
    let first = SymbolAddress::parse("rift://symbol/rust/app/parse")?;
    let second = SymbolAddress::parse("rift://symbol/rust/app/other")?;
    let mut record = commit("c1", None, 1, "capture contribution owners");
    let mut ownerless = changed("physical.rs", None, Some("new"));
    ownerless.after = None;
    ownerless.change.after.as_mut().ok_or("after")?.fqdn = None;
    record.contributions = vec![ownerless; 300];
    record
        .contributions
        .extend(vec![changed("repeated.rs", None, Some("new")); 300]);
    let mut partner = changed("partner.rs", None, Some("new"));
    partner.after = Some(second.clone());
    record.contributions.push(partner.clone());
    record.complete = false;
    store.filler()?.ok_or("filler")?.write_batch(&[record])?;
    let reads = store.reader().connect()?;
    let held = reads.commit("c1")?.ok_or("commit")?;
    assert!(!held.complete);
    assert!(!held.boundary);
    assert_eq!(reads.changed_owners(&held)?, vec![second.clone(), first]);
    assert_eq!(
        reads.contribution_changes_for(&held, &second, "partner.rs")?,
        vec![partner]
    );
    assert!(
        reads
            .contribution_changes_for(&held, &second, "repeated.rs")?
            .is_empty()
    );
    Ok(())
}

#[test]
fn rebuilding_one_stale_scope_preserves_another_owners_history() -> TestResult {
    let folder = tempfile::tempdir()?;
    let first = StoreLocation::repository(folder.path(), "first");
    let second = StoreLocation::repository(folder.path(), "second");
    let first_store = HistoryStore::open(&first)?;
    let second_store = HistoryStore::open(&second)?;
    first_store
        .filler()?
        .ok_or("first filler")?
        .write_batch(&[commit("lost", None, 1, "stale")])?;
    let kept = commit("kept", None, 2, "other owner");
    second_store
        .filler()?
        .ok_or("second filler")?
        .write_batch(std::slice::from_ref(&kept))?;
    let db = rusqlite::Connection::open(first.database())?;
    let id: i64 = db.query_row(
        "SELECT id FROM history_scopes WHERE revision='first'",
        [],
        |row| row.get(0),
    )?;
    db.execute_batch(&format!("DROP TABLE history_{id}_changed_paths; CREATE TABLE history_{id}_changed_paths(commit_row INTEGER,path TEXT,old_blob TEXT,new_blob TEXT)"))?;
    drop(db);
    drop(first_store);
    let rebuilt = HistoryStore::open(&first)?;
    assert!(rebuilt.reader().connect()?.commit("lost")?.is_none());
    let reads = second_store.reader().connect()?;
    let held = reads.commit("kept")?.ok_or("other owner retained")?;
    assert_captured(&reads, &held, &kept.contributions)?;
    rebuilt
        .filler()?
        .ok_or("rebuilt filler")?
        .write_batch(&[commit("fresh", None, 3, "fresh")])?;
    assert!(rebuilt.reader().connect()?.commit("fresh")?.is_some());
    Ok(())
}

#[test]
fn a_current_store_reopens_while_another_connection_holds_the_write_lock() -> TestResult {
    let folder = tempfile::tempdir()?;
    let store = filled(folder.path(), "held")?;
    let writer = rusqlite::Connection::open(store.location().database())?;
    writer.execute_batch("BEGIN IMMEDIATE")?;
    let reopened = HistoryStore::open(&StoreLocation::new(folder.path(), "held"))?;
    assert_eq!(
        reopened.reader().connect()?.commit("c3")?,
        store.reader().connect()?.commit("c3")?
    );
    writer.execute_batch("ROLLBACK")?;
    Ok(())
}

#[test]
fn repository_raw_revisions_keep_bounded_lock_names_and_restart_identity() -> TestResult {
    let root = tempfile::tempdir()?;
    let revision = serde_json::json!(["owner/path", "λ".repeat(16_384), [0, 255]]).to_string();
    let location = StoreLocation::repository(root.path(), &revision);
    let first = HistoryStore::open(&location)?;
    let lock = first.fill_lock_path();
    assert!(lock.file_name().ok_or("lock name")?.len() < 64);
    assert_eq!(lock, HistoryStore::open(&location)?.fill_lock_path());
    let other = HistoryStore::open(&StoreLocation::repository(root.path(), "other"))?;
    assert!(other.sweep()?.deleted().is_empty());
    drop(first);
    assert_eq!(other.sweep()?.deleted(), [revision.as_str()]);
    let reopened = HistoryStore::open(&location)?;
    assert_ne!(lock, reopened.fill_lock_path());
    assert!(location.has_scope()?);
    Ok(())
}

#[test]
fn repository_open_retries_a_scope_swept_before_its_live_lock() -> TestResult {
    let root = tempfile::tempdir()?;
    let active = HistoryStore::open(&StoreLocation::repository(root.path(), "active"))?;
    let target = StoreLocation::repository(root.path(), "target");
    let mut attempts = 0;
    let opened = HistoryStore::open_checked(&target, &mut || {
        attempts += 1;
        if attempts == 1 {
            assert_eq!(
                active.sweep().expect("sweep selected scope").deleted(),
                ["target"]
            );
        }
    })?;
    assert_eq!(attempts, 2);
    assert!(opened.location().has_scope()?);
    assert!(active.sweep()?.deleted().is_empty());
    drop(opened);
    assert_eq!(active.sweep()?.deleted(), ["target"]);
    let error = HistoryStore::open_checked(&target, &mut || {
        assert_eq!(
            active.sweep().expect("retire selected scope").deleted(),
            ["target"]
        );
    })
    .expect_err("repeatedly retired scope is refused");
    assert_eq!(
        error.slug(),
        rift_error::errors::history_store::lock_unstable::SLUG
    );
    assert!(!target.has_scope()?);
    Ok(())
}
