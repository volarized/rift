//! A derivation's table namespace in the repository database.

use rusqlite::{CachedStatement, Connection, OptionalExtension as _, TransactionBehavior};

/// SQL templates mark every history table, index and FTS identifier with `@`.
/// Only SQLite's integer registry key contributes to an identifier. Revisions remain bound values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Namespace(Option<i64>);

impl Namespace {
    pub(crate) const fn id(self) -> Option<i64> {
        self.0
    }

    pub(crate) fn all(db: &Connection) -> rusqlite::Result<Vec<(Self, String)>> {
        db.prepare("SELECT id, revision FROM history_scopes ORDER BY id")?
            .query_map([], |row| Ok((Self(Some(row.get(0)?)), row.get(1)?)))?
            .collect()
    }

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

    pub(crate) fn rebuild(self, db: &mut Connection, schema: &str) -> rusqlite::Result<()> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if crate::database::current_tables(&tx, self)? {
            // Existing stores gain publication tracking without losing any rows.
            tx.execute_batch(&self.sql(crate::database::PUBLICATION_SCHEMA))?;
            return tx.commit();
        }
        let tables = if self.0.is_some() {
            let prefix = self.sql("@");
            tx.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND substr(name,1,length(?1))=?1 ORDER BY sql LIKE 'CREATE VIRTUAL TABLE%' DESC,name")?
                .query_map([prefix], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            [
                "publication",
                "commit_text",
                "contribution_changes",
                "changed_paths",
                "commits",
                "unanalyzed_commits",
                "renamed_paths",
                "moved_declarations",
                "changed_declarations",
            ]
            .map(str::to_owned)
            .to_vec()
        };
        for table in tables {
            tx.execute_batch(&format!(
                "DROP TABLE IF EXISTS \"{}\"",
                table.replace('"', "\"\"")
            ))?;
        }
        tx.execute_batch(&self.sql(schema))?;
        tx.commit()
    }

    pub(crate) fn drop_released(
        db: &mut Connection,
        revision: &str,
        expected: Self,
    ) -> rusqlite::Result<()> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(scope) = Self::find(&tx, revision)?
            && scope == expected
        {
            tx.execute_batch(&scope.sql(
                "DROP TABLE IF EXISTS @publication; DROP TABLE @commit_text; DROP TABLE @contribution_changes; DROP TABLE @changed_paths; DROP TABLE @commits; DROP TABLE IF EXISTS @unanalyzed_commits;",
            ))?;
            tx.execute("DELETE FROM history_scopes WHERE revision=?1", [revision])?;
        }
        tx.commit()
    }
}
