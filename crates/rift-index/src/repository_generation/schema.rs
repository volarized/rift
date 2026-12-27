use rusqlite::{Connection, Transaction, TransactionBehavior};

/// The statements that create the repository generation tables, in order. `SQLite`
/// stores each as written, so a store of another layout compares unequal at open.
const LAYOUT: &[&str] = &[
    "CREATE TABLE repo_seed_scopes(
        id INTEGER PRIMARY KEY AUTOINCREMENT, inputs BLOB NOT NULL UNIQUE
    )",
    "CREATE TABLE repo_generations(
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        scope BLOB NOT NULL,
        parent INTEGER REFERENCES repo_generations,
        revision TEXT NOT NULL,
        git_commit TEXT,
        documents INTEGER NOT NULL DEFAULT 0
    )",
    "CREATE INDEX repo_generation_parent ON repo_generations(parent)",
    // A checkout's head, with what the projections it serves hold together.
    "CREATE TABLE repo_views(
        id INTEGER PRIMARY KEY,
        scope BLOB NOT NULL, registration BLOB NOT NULL,
        generation INTEGER NOT NULL REFERENCES repo_generations,
        documents INTEGER NOT NULL DEFAULT 0, tokens INTEGER NOT NULL DEFAULT 0,
        file_rows INTEGER NOT NULL DEFAULT 0,
        UNIQUE(scope,registration)
    )",
    // The projection a checkout's head serves at each path, moved with the head.
    "CREATE TABLE repo_live(
        view INTEGER NOT NULL REFERENCES repo_views ON DELETE CASCADE,
        path TEXT NOT NULL, lexical INTEGER NOT NULL,
        PRIMARY KEY(view,path)
    ) WITHOUT ROWID",
    "CREATE UNIQUE INDEX repo_live_lexical ON repo_live(view,lexical)",
    // The files `selection` admits of each retained commit.
    "CREATE TABLE repo_commits(
        scope BLOB NOT NULL, selection TEXT NOT NULL, oid TEXT NOT NULL,
        generation INTEGER NOT NULL REFERENCES repo_generations,
        position INTEGER NOT NULL,
        PRIMARY KEY(scope,selection,oid)
    ) WITHOUT ROWID",
    "CREATE INDEX repo_commits_generation ON repo_commits(generation)",
    // Generations their writer has not published yet, with the change in lexical documents
    // counted so far. No view names them, so compaction keeps them by this table.
    "CREATE TABLE repo_stages(
        generation INTEGER PRIMARY KEY REFERENCES repo_generations ON DELETE CASCADE,
        documents INTEGER NOT NULL DEFAULT 0
    )",
    "CREATE TABLE repo_payloads(
        source_key TEXT PRIMARY KEY, bytes BLOB NOT NULL
    ) WITHOUT ROWID",
    "CREATE TABLE repo_semantic_contexts(
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        scope BLOB NOT NULL, language TEXT NOT NULL, bytes BLOB NOT NULL,
        UNIQUE(scope,language,bytes)
    )",
    "CREATE TABLE repo_semantic(
        id INTEGER PRIMARY KEY, bytes BLOB NOT NULL,
        context INTEGER NOT NULL REFERENCES repo_semantic_contexts
    )",
    "CREATE TABLE repo_paths(
        generation INTEGER NOT NULL REFERENCES repo_generations ON DELETE CASCADE,
        path TEXT NOT NULL,
        source TEXT REFERENCES repo_payloads, executable INTEGER NOT NULL,
        lexical INTEGER, semantic INTEGER REFERENCES repo_semantic,
        PRIMARY KEY(generation,path),
        CHECK (source IS NOT NULL OR (executable=0 AND lexical IS NULL AND semantic IS NULL))
    ) WITHOUT ROWID",
    "CREATE INDEX repo_paths_path ON repo_paths(path,generation)",
    "CREATE TABLE repo_lexical_contexts(
        generation INTEGER NOT NULL, path TEXT NOT NULL,
        context TEXT NOT NULL,
        PRIMARY KEY(generation,path),
        FOREIGN KEY(generation,path) REFERENCES repo_paths(generation,path)
            ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
    ) WITHOUT ROWID",
    "CREATE INDEX repo_paths_semantic_source ON repo_paths(path,source,generation DESC)
        WHERE semantic IS NOT NULL",
    "CREATE TABLE repo_scopes(
        scope BLOB PRIMARY KEY, analyzer TEXT NOT NULL
    ) WITHOUT ROWID",
];

/// Creates the repository index layout. A store whose layout objects differ from it has
/// them dropped and created again, the rule [`crate::database`] applies to the workspace
/// index: stale rows are rebuilt, never altered, and retained commits are seeded again.
pub(crate) fn initialize(db: &Connection) -> rusqlite::Result<()> {
    let layout = LAYOUT
        .iter()
        .map(|statement| (*statement).to_owned())
        .chain(crate::repository_lexical::layout())
        .collect::<Vec<_>>();
    let stored = {
        let mut query = db.prepare(crate::database::LAYOUT_OBJECTS)?;
        query
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<(String, String, String, String)>>>()?
    };
    let Some(drops) = crate::database::stale_layout_drops(&stored, &layout) else {
        return Ok(());
    };
    // One savepoint holds the rebuild, so references between dropped tables are checked
    // once every table is gone.
    db.execute_batch("SAVEPOINT layout_rebuild; PRAGMA defer_foreign_keys=ON;")?;
    for drop in drops {
        db.execute(&drop, [])?;
    }
    for statement in &layout {
        db.execute(statement, [])?;
    }
    db.execute_batch("RELEASE layout_rebuild;")
}

/// Deletes the checkout views, retained commits and generations of every scope `analyzer`
/// did not register, with the other revisions' registrations. Generations whose scope no
/// revision registered go with them.
pub(crate) fn retire(tx: &Transaction<'_>, analyzer: &str) -> rusqlite::Result<()> {
    for table in ["repo_views", "repo_commits", "repo_generations"] {
        tx.execute(
            &format!(
                "DELETE FROM {table} WHERE scope NOT IN
                    (SELECT scope FROM repo_scopes WHERE analyzer=?1)"
            ),
            [analyzer],
        )?;
    }
    tx.execute("DELETE FROM repo_scopes WHERE analyzer!=?1", [analyzer])?;
    Ok(())
}

/// Deletes source payloads, semantic facts and lexical projections no generation path
/// references.
pub(crate) fn release_unreferenced(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DELETE FROM repo_payloads WHERE source_key NOT IN (
            SELECT source FROM repo_paths WHERE source IS NOT NULL
        );
        DELETE FROM repo_semantic WHERE id NOT IN (
            SELECT semantic FROM repo_paths WHERE semantic IS NOT NULL
        );
        DELETE FROM repo_semantic_contexts WHERE id NOT IN (
            SELECT context FROM repo_semantic
        );",
    )?;
    crate::repository_lexical::release_unreferenced(tx)
}

pub(crate) fn compact(
    db: &mut Connection,
    (database, common_directory): (&std::path::Path, &std::path::Path),
    retire: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>,
    progress: &dyn Fn(rift_protocol::lock::IndexCompactStep),
) -> rusqlite::Result<()> {
    initialize(db)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    retire(&tx)?;
    release_removed_checkouts(&tx, common_directory)?;
    super::stage::release_abandoned(&tx, database)?;
    // Keep all checkout and retained commit parents visible while removing abandoned generations.
    tx.execute_batch("WITH RECURSIVE live(id) AS (
        SELECT generation FROM repo_views UNION SELECT generation FROM repo_commits
        UNION SELECT generation FROM repo_stages
        UNION SELECT g.parent FROM repo_generations g JOIN live ON g.id=live.id WHERE g.parent IS NOT NULL
    ) DELETE FROM repo_generations WHERE id NOT IN (SELECT id FROM live);")?;
    // Fold an unpinned parent into its only child. Preserve shared ancestry across branches.
    // A staged child still takes paths, and its count is relative to the parent it started
    // from, so its parent stays as it is.
    let candidates = {
        let mut query = tx.prepare(
            "SELECT p.id,c.id FROM repo_generations p
            JOIN repo_generations c ON c.parent=p.id
            WHERE NOT EXISTS(SELECT 1 FROM repo_views WHERE generation=p.id)
            AND NOT EXISTS(SELECT 1 FROM repo_commits WHERE generation=p.id)
            AND NOT EXISTS(SELECT 1 FROM repo_stages WHERE generation=c.id)
            AND NOT EXISTS(SELECT 1 FROM repo_generations s WHERE s.parent=p.id AND s.id!=c.id)
            ORDER BY p.id DESC",
        )?;
        query
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?
    };
    // Later parents fold first, so a long chain does not copy a full baseline at every step.
    let mut folded = std::collections::HashMap::new();
    for (parent, child) in candidates {
        let child = folded.get(&child).copied().unwrap_or(child);
        tx.execute(
            "INSERT INTO repo_lexical_contexts SELECT ?1,prior.path,prior.context
             FROM repo_lexical_contexts prior WHERE prior.generation=?2
             AND NOT EXISTS(SELECT 1 FROM repo_paths chosen WHERE chosen.generation=?1 AND chosen.path=prior.path)",
            [child, parent],
        )?;
        tx.execute("INSERT OR IGNORE INTO repo_paths SELECT ?1,path,source,executable,lexical,semantic FROM repo_paths WHERE generation=?2",[child,parent])?;
        tx.execute("UPDATE repo_generations SET parent=(SELECT parent FROM repo_generations WHERE id=?2) WHERE id=?1",[child,parent])?;
        tx.execute("DELETE FROM repo_generations WHERE id=?1", [parent])?;
        folded.insert(parent, child);
    }
    tx.execute("DELETE FROM repo_paths WHERE source IS NULL AND generation IN (SELECT id FROM repo_generations WHERE parent IS NULL)", [])?;
    crate::repository_lexical::repair(&tx)?;
    release_unreferenced(&tx)?;
    crate::repository_lexical::optimize(&tx, progress)?;
    tx.commit()
}

// The Git administrative directory survives a checkout move and a locked/offline worktree.
// Hold the SQLite write transaction while comparing markers so a new published head cannot
// appear between enumeration and removal.
fn release_removed_checkouts(
    tx: &rusqlite::Transaction<'_>,
    common: &std::path::Path,
) -> rusqlite::Result<()> {
    let markers =
        registrations(common).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    let stale = tx
        .prepare("SELECT DISTINCT registration FROM repo_views")?
        .query_map([], |row| row.get::<_, [u8; 16]>(0))?
        .filter(|entry| entry.as_ref().map_or(true, |id| !markers.contains(id)))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut remove = tx.prepare("DELETE FROM repo_views WHERE registration=?1")?;
    for id in stale {
        remove.execute([id])?;
    }
    Ok(())
}

/// Reads checkout identities from Git administrative directories, including locked worktrees.
pub(super) fn registrations(
    common: &std::path::Path,
) -> std::io::Result<std::collections::BTreeSet<[u8; 16]>> {
    let mut directories = vec![common.to_owned()];
    match std::fs::read_dir(common.join("worktrees")) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    directories.push(entry.path());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut markers = std::collections::BTreeSet::new();
    for dir in directories {
        match super::read_registration(&dir.join("rift-worktree-id")) {
            Ok(id) => {
                markers.insert(id);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(markers)
}
