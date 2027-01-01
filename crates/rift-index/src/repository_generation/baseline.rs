//! The oldest retained commit names the files it inherited. Move the
//! checkpoint by the intervening deltas, preserving each file's original
//! history projection even when its writer leaves the window.

use rusqlite::{OptionalExtension as _, Transaction, params};

use super::RepositoryView;

impl RepositoryView {
    pub(super) fn advance_baseline(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        let selection = params![self.scope, self.selection];
        let first = tx
            .query_row(
                "SELECT generation FROM repo_commits WHERE scope=?1 AND selection=?2
                 ORDER BY position LIMIT 1",
                selection,
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        let Some(first) = first else {
            tx.execute(
                "DELETE FROM repo_roots WHERE scope=?1 AND selection=?2",
                selection,
            )?;
            return Ok(());
        };
        let previous = tx
            .query_row(
                "SELECT generation FROM repo_roots WHERE scope=?1 AND selection=?2",
                selection,
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten();
        if previous == Some(first) {
            return Ok(());
        }
        let mut steps = Vec::new();
        let mut current = Some(first);
        let mut parent = tx.prepare_cached("SELECT parent FROM repo_generations WHERE id=?1")?;
        while current != previous {
            let Some(id) = current else { break };
            steps.push(id);
            current = parent.query_row([id], |row| row.get(0))?;
        }
        // A newly seeded or wider window starts with a complete tree.
        let root = tx.query_row(
            "INSERT INTO repo_roots(scope,selection,generation) VALUES(?1,?2,?3)
             ON CONFLICT(scope,selection) DO UPDATE SET generation=excluded.generation RETURNING id",
            params![self.scope, self.selection, first],
            |row| row.get::<_, i64>(0),
        )?;
        if previous != current {
            tx.execute("DELETE FROM repo_root_files WHERE root=?1", [root])?;
        }
        let mut remove = tx.prepare_cached(
            "DELETE FROM repo_root_files WHERE root=?1 AND path IN
             (SELECT path FROM repo_paths WHERE generation=?2 AND source IS NULL)",
        )?;
        let mut put = tx.prepare_cached(
            "INSERT OR REPLACE INTO repo_root_files(root,path,generation)
             SELECT ?1,path,generation FROM repo_paths WHERE generation=?2 AND source IS NOT NULL",
        )?;
        for step in steps.into_iter().rev() {
            remove.execute([root, step])?;
            put.execute([root, step])?;
        }
        Ok(())
    }
}
