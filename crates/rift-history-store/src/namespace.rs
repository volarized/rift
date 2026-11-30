//! A derivation's table namespace in the repository database.

use rusqlite::{CachedStatement, Connection, OptionalExtension as _, TransactionBehavior};

/// SQL templates mark every history table, index and FTS identifier with `@`.
/// Only SQLite's integer registry key contributes to an identifier. Revisions remain bound values.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Namespace(Option<i64>);

impl Namespace {
    pub(crate) fn sql(self, sql: &str) -> String {
        match self.0 {
            Some(id) => sql.replace('@', &format!("history_{id}_")),
            None => sql.replace('@', ""),
        }
    }
    pub(crate) fn prepare<'db>(
        self,
        db: &'db Connection,
        sql: &str,
    ) -> rusqlite::Result<CachedStatement<'db>> {
        db.prepare_cached(&self.sql(sql))
    }

    pub(crate) fn find(db: &Connection, revision: &str) -> rusqlite::Result<Option<Self>> {
        if !db
            .prepare_cached(
                "SELECT 1 FROM sqlite_schema WHERE type='table' AND name='history_scopes'",
            )?
            .exists([])?
        {
            return Ok(None);
        }
        db.query_row(
            "SELECT id FROM history_scopes WHERE revision=?1",
            [revision],
            |row| Ok(Self(Some(row.get(0)?))),
        )
        .optional()
    }

    pub(crate) fn create(
        db: &mut Connection,
        revision: Option<&str>,
        schema: &str,
    ) -> rusqlite::Result<Self> {
        let Some(revision) = revision else {
            let local = Self::default();
            db.execute_batch(&local.sql(schema))?;
            return Ok(local);
        };
        if let Some(existing) = Self::find(db, revision)? {
            return Ok(existing);
        }
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS history_scopes(id INTEGER PRIMARY KEY AUTOINCREMENT,revision TEXT UNIQUE NOT NULL);")?;
        tx.execute(
            "INSERT OR IGNORE INTO history_scopes(revision) VALUES(?1)",
            [revision],
        )?;
        let scope = Self::find(&tx, revision)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        tx.execute_batch(&scope.sql(schema))?;
        tx.commit()?;
        Ok(scope)
    }

    pub(crate) fn drop_released(db: &mut Connection, revision: &str) -> rusqlite::Result<()> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(scope) = Self::find(&tx, revision)? {
            tx.execute_batch(&scope.sql("DROP TABLE @commit_text; DROP TABLE @changed_declarations;
                DROP TABLE @moved_declarations; DROP TABLE @renamed_paths; DROP TABLE @changed_paths;
                DROP TABLE @commits;"))?;
            tx.execute("DELETE FROM history_scopes WHERE revision=?1", [revision])?;
        }
        tx.commit()
    }
}
