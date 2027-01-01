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
        commit_files INTEGER, commit_bytes INTEGER,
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
        depth INTEGER NOT NULL DEFAULT 0, dead INTEGER NOT NULL DEFAULT 0,
        UNIQUE(scope,registration)
    )",
    "CREATE INDEX repo_views_generation ON repo_views(generation)",
    // The file a checkout's head serves at each path, moved with the head.
    "CREATE TABLE repo_live(
        view INTEGER NOT NULL REFERENCES repo_views ON DELETE CASCADE,
        path TEXT NOT NULL, generation INTEGER NOT NULL, lexical INTEGER,
        PRIMARY KEY(view,path)
    ) WITHOUT ROWID",
    "CREATE INDEX repo_live_generation ON repo_live(generation)",
    "CREATE UNIQUE INDEX repo_live_lexical ON repo_live(view,lexical)",
    // The files `selection` admits of each retained commit.
    "CREATE TABLE repo_commits(
        scope BLOB NOT NULL, selection TEXT NOT NULL, oid TEXT NOT NULL,
        generation INTEGER NOT NULL REFERENCES repo_generations,
        position INTEGER NOT NULL,
        PRIMARY KEY(scope,selection,oid)
    ) WITHOUT ROWID",
    "CREATE INDEX repo_commits_generation ON repo_commits(generation)",
    "CREATE INDEX repo_commit_positions ON repo_commits(scope,selection,position)",
    // A sliding checkpoint of the oldest retained tree. The generation of
    // each file is its actual writer, which may have left the window.
    "CREATE TABLE repo_roots(
        id INTEGER PRIMARY KEY, scope BLOB NOT NULL, selection TEXT NOT NULL,
        generation INTEGER UNIQUE REFERENCES repo_generations ON DELETE CASCADE,
        UNIQUE(scope,selection)
    )",
    "CREATE TABLE repo_root_files(
        root INTEGER NOT NULL REFERENCES repo_roots ON DELETE CASCADE,
        path TEXT NOT NULL, generation INTEGER NOT NULL,
        PRIMARY KEY(root,path)
    ) WITHOUT ROWID",
    "CREATE INDEX repo_root_origins ON repo_root_files(generation,path)",
    // Generations their writer has not published yet, with the change in lexical documents
    // counted so far. No view names them, so compaction keeps them by this table.
    "CREATE TABLE repo_stages(
        registration BLOB, edited TEXT,
        generation INTEGER PRIMARY KEY REFERENCES repo_generations ON DELETE CASCADE,
        documents INTEGER NOT NULL DEFAULT 0
    )",
    "CREATE TABLE repo_payloads(
        source_key TEXT NOT NULL PRIMARY KEY, bytes BLOB NOT NULL
    )",
    "CREATE TABLE repo_semantic_contexts(
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        scope BLOB NOT NULL, language TEXT NOT NULL, bytes BLOB NOT NULL,
        UNIQUE(scope,language,bytes)
    )",
    "CREATE TABLE repo_semantic(
        id INTEGER PRIMARY KEY, replay_zstd BLOB NOT NULL,
        context INTEGER NOT NULL REFERENCES repo_semantic_contexts
    )",
    "CREATE TABLE repo_paths(
        generation INTEGER NOT NULL REFERENCES repo_generations ON DELETE CASCADE,
        path TEXT NOT NULL,
        source TEXT REFERENCES repo_payloads, executable INTEGER NOT NULL,
        lexical INTEGER, semantic INTEGER REFERENCES repo_semantic,
        angular INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(generation,path),
        CHECK (source IS NOT NULL OR (executable=0 AND lexical IS NULL AND semantic IS NULL))
    ) WITHOUT ROWID",
    "CREATE INDEX repo_paths_lexical ON repo_paths(lexical) WHERE lexical IS NOT NULL",
    "CREATE INDEX repo_paths_source ON repo_paths(source) WHERE source IS NOT NULL",
    "CREATE INDEX repo_paths_semantic ON repo_paths(semantic) WHERE semantic IS NOT NULL",
    "CREATE INDEX repo_paths_path ON repo_paths(path,generation)",
    "CREATE TABLE repo_lexical_contexts(
        generation INTEGER NOT NULL, path TEXT NOT NULL,
        context TEXT NOT NULL,
        PRIMARY KEY(generation,path),
        FOREIGN KEY(generation,path) REFERENCES repo_paths(generation,path)
            ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
    ) WITHOUT ROWID",
    // A component names its templates even before they exist or share its package.
    "CREATE TABLE repo_component_templates(
        generation INTEGER NOT NULL, path TEXT NOT NULL, template TEXT NOT NULL,
        PRIMARY KEY(generation,path,template),
        FOREIGN KEY(generation,path) REFERENCES repo_paths(generation,path)
            ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
    ) WITHOUT ROWID",
    "CREATE INDEX repo_component_paths ON repo_component_templates(path)",
    // Only the seed writer uses this index. The empty manifest lists all
    // references. Each other entry names a possible package boundary.
    "CREATE TABLE repo_template_links(
        root INTEGER NOT NULL REFERENCES repo_roots ON DELETE CASCADE,
        component TEXT NOT NULL, template TEXT NOT NULL, manifest TEXT NOT NULL,
        PRIMARY KEY(root,component,template,manifest)
    ) WITHOUT ROWID",
    "CREATE INDEX repo_template_owners ON repo_template_links(root,manifest,template,component)",
    // Components whose links have moved since the last atomic publication.
    "CREATE TABLE repo_template_edits(
        root INTEGER NOT NULL REFERENCES repo_roots ON DELETE CASCADE,
        component TEXT NOT NULL,
        PRIMARY KEY(root,component)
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
    for table in [
        "repo_views",
        "repo_commits",
        "repo_roots",
        "repo_generations",
    ] {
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
    release_payloads(tx)?;
    crate::repository_lexical::release_unreferenced(tx)
}

fn release_payloads(tx: &Transaction<'_>) -> rusqlite::Result<()> {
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
    )
}

pub(crate) fn compact(
    db: &mut Connection,
    (database, common_directory): (&std::path::Path, &std::path::Path),
    retire: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>,
) -> rusqlite::Result<()> {
    initialize(db)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    retire(&tx)?;
    release_removed_checkouts(&tx, common_directory)?;
    for id in super::stage::abandoned(&tx, database)?.into_iter().rev() {
        tx.execute("DELETE FROM repo_generations WHERE id=?1", [id])?;
    }
    release_unreachable(&tx)?;
    fold(&tx, None)?;
    tx.execute("UPDATE repo_views SET depth=0,dead=0", [])?;
    tx.execute("DELETE FROM repo_paths WHERE source IS NULL AND generation IN (SELECT id FROM repo_generations WHERE parent IS NULL)", [])?;
    crate::repository_lexical::repair(&tx)?;
    release_unreferenced(&tx)?;
    tx.commit()
}

fn release_unreachable(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    // Keep all checkout and retained commit parents visible while removing abandoned generations.
    tx.execute_batch("WITH RECURSIVE live(id) AS (
        SELECT generation FROM repo_views UNION SELECT generation FROM repo_commits
        UNION SELECT generation FROM repo_stages
        UNION SELECT g.parent FROM repo_generations g JOIN live ON g.id=live.id WHERE g.parent IS NOT NULL
    ) DELETE FROM repo_generations WHERE id NOT IN (SELECT id FROM live);")
}

/// Check before taking a write lock, then check again in the transaction so a
/// checkout published between the two reads survives. A history-only file has no views.
pub(crate) fn prune_checkouts(
    db: &mut Connection,
    common: &std::path::Path,
    action: &dyn Fn(&'static str),
) -> rusqlite::Result<Option<&'static str>> {
    use crate::repository_content::{AnalyzerRevision, foreign_rows, retire};

    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='repo_views')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    let analyzer = AnalyzerRevision::current();
    let step = if foreign_rows(db, &analyzer)? {
        "removing outdated index data"
    } else if !stale_registrations(db, common)?.is_empty() {
        "removing data from deleted worktrees"
    } else {
        return Ok(None);
    };
    action(step);

    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let outdated = foreign_rows(&tx, &analyzer)?;
    if outdated {
        retire(&tx, &analyzer)?;
    }
    let removed = release_removed_checkouts(&tx, common)?;
    if removed {
        release_unreachable(&tx)?;
    }
    if removed || outdated {
        release_payloads(&tx)?;
        crate::repository_lexical::release_history(&tx)?;
    }
    tx.commit()?;
    Ok((removed || outdated).then_some(step))
}

// The Git administrative directory survives a checkout move and a locked/offline worktree.
// Hold the SQLite write transaction while comparing markers so a new published head cannot
// appear between enumeration and removal.
fn release_removed_checkouts(
    tx: &rusqlite::Transaction<'_>,
    common: &std::path::Path,
) -> rusqlite::Result<bool> {
    let stale = stale_registrations(tx, common)?;
    let mut remove = tx.prepare("DELETE FROM repo_views WHERE registration=?1")?;
    for id in &stale {
        remove.execute([id])?;
    }
    Ok(!stale.is_empty())
}

fn stale_registrations(
    db: &Connection,
    common: &std::path::Path,
) -> rusqlite::Result<Vec<Vec<u8>>> {
    let markers =
        registrations(common).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    db.prepare("SELECT DISTINCT registration FROM repo_views")?
        .query_map([], |row| row.get::<_, Vec<u8>>(0))?
        .filter(|entry| entry.as_ref().map_or(true, |id| !markers.contains(id)))
        .collect()
}

/// Reads checkout identities from Git administrative directories, including locked worktrees.
pub(super) fn registrations(
    common: &std::path::Path,
) -> std::io::Result<std::collections::BTreeSet<Vec<u8>>> {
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
        let registration = if dir == common {
            super::read_registration(&dir.join("rift-worktree-id")).map(|id| id.to_vec())
        } else {
            super::linked_registration(&dir).map(|(_, id)| id)
        };
        match registration {
            Ok(id) => {
                markers.insert(id);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(markers)
}

/// Retain a short line of recent snapshots for readers. Once 16 edits have
/// accumulated, fold if over three quarters of the documents are dead. At
/// depth 33 fold even a line of additions. A shared parent stays in place.
const DUE: &str = "depth>32 OR (depth>=16 AND dead>3*documents)";

pub(super) fn due(tx: &Transaction<'_>, view: i64) -> rusqlite::Result<bool> {
    tx.query_row(
        &format!("SELECT {DUE} FROM repo_views WHERE id=?1"),
        [view],
        |row| row.get(0),
    )
}

pub(crate) fn compact_checkouts(db: &mut Connection) -> rusqlite::Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let heads = tx
        .prepare(&format!("SELECT id,generation FROM repo_views WHERE {DUE}"))?
        .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (view, head) in heads {
        fold(&tx, Some(head))?;
        tx.execute("UPDATE repo_views SET depth=0,dead=0 WHERE id=?1", [view])?;
    }
    tx.commit()
}

fn fold(tx: &Transaction<'_>, head: Option<i64>) -> rusqlite::Result<()> {
    // Fold an unpinned parent into its only child. Preserve shared ancestry across branches.
    // A staged child still takes paths, and its count is relative to the parent it started
    // from, so its parent stays as it is.
    let candidates = {
        let mut query = tx.prepare(&format!(
            "{} SELECT p.id,c.id FROM repo_generations p
            JOIN repo_generations c ON c.parent=p.id
            WHERE NOT EXISTS(SELECT 1 FROM repo_views WHERE generation=p.id)
            AND NOT EXISTS(SELECT 1 FROM repo_commits WHERE generation=p.id)
            AND NOT EXISTS(SELECT 1 FROM repo_stages WHERE generation=c.id)
            AND NOT EXISTS(SELECT 1 FROM repo_generations s WHERE s.parent=p.id AND s.id!=c.id)
            AND (?1 IS NULL OR c.id IN (SELECT id FROM ancestors))",
            super::read::ANCESTORS
        ))?;
        query
            .query_map([head], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    // A stage reserves its ID before an edit can become its parent. Walk
    // each unbranched run from its surviving child back to the oldest parent.
    let parents = candidates
        .into_iter()
        .map(|(parent, child)| (child, parent))
        .collect::<std::collections::HashMap<_, _>>();
    let removed = parents
        .values()
        .copied()
        .collect::<std::collections::HashSet<_>>();
    for child in parents.keys().copied().filter(|id| !removed.contains(id)) {
        let mut current = child;
        while let Some(&parent) = parents.get(&current) {
            current = parent;
            if head.is_some() {
                release_replaced(tx, child, parent)?;
            }
            tx.execute(
            "INSERT INTO repo_lexical_contexts SELECT ?1,prior.path,prior.context
             FROM repo_lexical_contexts prior WHERE prior.generation=?2
             AND NOT EXISTS(SELECT 1 FROM repo_paths chosen WHERE chosen.generation=?1 AND chosen.path=prior.path)",
            [child, parent],
        )?;
            tx.execute(
                "INSERT INTO repo_component_templates SELECT ?1,prior.path,prior.template
                 FROM repo_component_templates prior WHERE prior.generation=?2
                 AND NOT EXISTS(SELECT 1 FROM repo_paths chosen WHERE chosen.generation=?1 AND chosen.path=prior.path)",
                [child, parent],
            )?;
            tx.execute("INSERT OR IGNORE INTO repo_paths SELECT ?1,path,source,executable,lexical,semantic,angular FROM repo_paths WHERE generation=?2",[child,parent])?;
            // A fold changes the physical writer. Carry its filled rows with it.
            tx.execute(
                "UPDATE repo_history_versions SET generation=?1 WHERE generation=?2
                 AND EXISTS(SELECT 1 FROM repo_root_files b
                     WHERE b.generation=?2 AND b.path=repo_history_versions.path)",
                [child, parent],
            )?;
            tx.execute(
                "UPDATE repo_root_files SET generation=?1 WHERE generation=?2",
                [child, parent],
            )?;
            tx.execute("UPDATE repo_generations SET parent=(SELECT parent FROM repo_generations WHERE id=?2) WHERE id=?1",[child,parent])?;
            tx.execute(
                "UPDATE repo_live SET generation=?1 WHERE generation=?2",
                [child, parent],
            )?;
            tx.execute("DELETE FROM repo_generations WHERE id=?1", [parent])?;
        }
    }
    Ok(())
}

/// Only the parent's shadowed files can lose their last reference during a fold.
fn release_replaced(tx: &Transaction<'_>, child: i64, parent: i64) -> rusqlite::Result<()> {
    let removed = tx
        .prepare(
            "DELETE FROM repo_paths WHERE generation=?1 AND path IN
        (SELECT path FROM repo_paths WHERE generation=?2) RETURNING source,lexical,semantic",
        )?
        .query_map([parent, child], RemovedFile::read)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    release_files(tx, removed)
}

pub(super) struct RemovedFile {
    source: Option<String>,
    lexical: Option<i64>,
    semantic: Option<i64>,
}

impl RemovedFile {
    pub(super) fn take(
        tx: &Transaction<'_>,
        generation: i64,
        path: &str,
    ) -> rusqlite::Result<Option<Self>> {
        use rusqlite::OptionalExtension as _;
        tx.prepare_cached(
            "DELETE FROM repo_paths WHERE generation=?1 AND path=?2 RETURNING source,lexical,semantic",
        )?.query_row(rusqlite::params![generation,path], Self::read).optional()
    }

    pub(super) fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            source: row.get(0)?,
            lexical: row.get(1)?,
            semantic: row.get(2)?,
        })
    }
}

/// Check references after writing the new paths. A staged edit can keep
/// the source or a run of lexical documents from the file it supersedes.
pub(super) fn release_files(
    tx: &Transaction<'_>,
    removed: Vec<RemovedFile>,
) -> rusqlite::Result<()> {
    if removed.is_empty() {
        return Ok(());
    }
    let mut projections = Vec::new();
    let mut source = tx.prepare_cached("DELETE FROM repo_payloads WHERE source_key=?1 AND NOT EXISTS(SELECT 1 FROM repo_paths WHERE source=?1)")?;
    let mut semantic = tx.prepare_cached("DELETE FROM repo_semantic WHERE id=?1 AND NOT EXISTS(SELECT 1 FROM repo_paths WHERE semantic=?1)")?;
    let mut used = tx.prepare_cached("SELECT 1 FROM repo_paths WHERE lexical=?1")?;
    for RemovedFile {
        source: key,
        lexical,
        semantic: facts,
    } in removed
    {
        if let Some(key) = key {
            source.execute([key])?;
        }
        if let Some(id) = facts {
            semantic.execute([id])?;
        }
        if let Some(id) = lexical
            && !used.exists([id])?
        {
            projections.push(id);
        }
    }
    crate::repository_lexical::release_selected(tx, &projections).map(|_| ())
}
