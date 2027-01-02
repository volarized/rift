//! Each commit keeps what its components name. A separate index of the
//! active links belongs to the seed writer alone. It can advance through
//! private commits without exposing a partial window to history readers.

use std::collections::{BTreeMap, BTreeSet};

use rift_analysis::FrameworkContext;
use rift_core::ProjectPath;
use rift_error::RiftError;
use rusqlite::{Connection, OptionalExtension as _, Transaction, params};

use super::{BusyWait, CommitWindow, RepositoryView, read};

#[derive(Default)]
pub(crate) struct CommitTemplates {
    /// Each target and the changed components that name it, even when it is missing.
    pub(crate) components: BTreeMap<ProjectPath, BTreeSet<ProjectPath>>,
    /// Replaced components that used to name at least one template.
    pub(crate) removed: BTreeSet<ProjectPath>,
    /// The changed sources that are Angular templates.
    pub(crate) angular: BTreeSet<ProjectPath>,
    /// Unchanged sources whose interpretation changed.
    pub(crate) inherited: BTreeMap<ProjectPath, bool>,
}

const ROOT: &str = "(SELECT id FROM repo_roots WHERE scope=?1 AND selection=?2)";

fn link(
    tx: &Transaction<'_>,
    root: i64,
    component: &ProjectPath,
    template: &ProjectPath,
) -> rusqlite::Result<()> {
    let mut insert = tx.prepare_cached(
        "INSERT INTO repo_template_links(root,component,template,manifest) VALUES(?1,?2,?3,?4)",
    )?;
    let mut put = |manifest: &str| {
        insert.execute(params![
            root,
            component.as_str(),
            template.as_str(),
            manifest
        ])
    };
    put("")?;
    for manifest in FrameworkContext::separating_manifests(component, template) {
        put(manifest.as_str())?;
    }
    Ok(())
}

impl CommitTemplates {
    pub(super) fn write(
        &self,
        view: &RepositoryView,
        tx: &Transaction<'_>,
        generation: i64,
        parent: Option<i64>,
        wait: &BusyWait<'_>,
    ) -> rusqlite::Result<()> {
        if parent.is_none() {
            tx.execute(
                "INSERT OR IGNORE INTO repo_roots(scope,selection) VALUES(?1,?2)",
                params![view.scope, view.selection],
            )?;
        }
        let root = view.root_id(tx)?;
        // Until publication, remember just the components to restore if this
        // seed fails. A new complete tree replaces the previous set of links.
        if parent.is_none() {
            tx.execute(
                "INSERT OR IGNORE INTO repo_template_edits
                 SELECT root,component FROM repo_template_links WHERE root=?1 AND manifest=''",
                [root],
            )?;
            tx.execute("DELETE FROM repo_template_links WHERE root=?1", [root])?;
        }
        if !self.removed.is_empty() || !self.components.is_empty() {
            let mut note =
                tx.prepare_cached("INSERT OR IGNORE INTO repo_template_edits VALUES(?1,?2)")?;
            let mut clear = tx
                .prepare_cached("DELETE FROM repo_template_links WHERE root=?1 AND component=?2")?;
            for component in &self.removed {
                wait.check()?;
                note.execute(params![root, component.as_str()])?;
                clear.execute(params![root, component.as_str()])?;
            }
            let mut add = tx.prepare_cached(
                "INSERT INTO repo_component_templates(generation,path,template) VALUES(?1,?2,?3)",
            )?;
            for (template, components) in &self.components {
                for component in components {
                    wait.check()?;
                    note.execute(params![root, component.as_str()])?;
                    add.execute(params![generation, component.as_str(), template.as_str()])?;
                    link(tx, root, component, template)?;
                }
            }
        }
        // Copy just the reference to the original blob. The new path gets its own
        // history rows, without reading or charging the source a second time.
        if !self.inherited.is_empty() {
            let mut replace = tx.prepare_cached(&format!(
                "{} INSERT INTO repo_paths(generation,path,source,executable,angular)
                 SELECT ?3,path,source,executable,?4 FROM picked WHERE source IS NOT NULL",
                read::picked(None)
            ))?;
            for (path, angular) in &self.inherited {
                wait.check()?;
                if replace.execute(params![parent, path.as_str(), generation, angular])? != 1 {
                    return Err(rusqlite::Error::QueryReturnedNoRows);
                }
            }
        }
        Ok(())
    }
}

impl RepositoryView {
    fn root_id(&self, db: &Connection) -> rusqlite::Result<i64> {
        db.query_row(
            &format!("SELECT {ROOT}"),
            params![self.scope, self.selection],
            |row| row.get(0),
        )
    }

    /// An amend can resume behind the published tip. A cancelled import can
    /// leave the links ahead of it. Both need only the intervening edits.
    pub(super) fn restore_links(
        &self,
        tx: &Transaction<'_>,
        parent: i64,
        wait: &BusyWait<'_>,
    ) -> rusqlite::Result<()> {
        let root = self.root_id(tx)?;
        tx.execute(
            "INSERT OR IGNORE INTO repo_template_edits
             SELECT ?1,p.path FROM repo_commits c CROSS JOIN repo_paths p
             WHERE c.scope=?2 AND c.selection=?3 AND p.generation=c.generation
               AND c.position>(SELECT position FROM repo_commits WHERE generation=?4)
               AND EXISTS(SELECT 1 FROM repo_component_templates t WHERE t.path=p.path)",
            params![root, self.scope, self.selection, parent],
        )?;
        let mut clear =
            tx.prepare_cached("DELETE FROM repo_template_links WHERE root=?1 AND component=?2")?;
        let mut edits =
            tx.prepare_cached("SELECT component FROM repo_template_edits WHERE root=?1")?;
        for component in edits.query_map([root], target)? {
            wait.check()?;
            let component = component?;
            clear.execute(params![root, component.as_str()])?;
            for template in templates(tx, parent, &component)? {
                link(tx, root, &component, &template)?;
            }
        }
        Ok(())
    }

    pub(super) fn accept_links(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        tx.execute(
            &format!("DELETE FROM repo_template_edits WHERE root={ROOT}"),
            params![self.scope, self.selection],
        )?;
        Ok(())
    }
}

fn templates(
    db: &Connection,
    parent: i64,
    path: &ProjectPath,
) -> rusqlite::Result<Vec<ProjectPath>> {
    db.prepare_cached(&format!(
        "{} SELECT t.template FROM picked p CROSS JOIN repo_component_templates t
         WHERE t.generation=p.generation AND t.path=p.path",
        read::picked(None)
    ))?
    .query_map(params![parent, path.as_str()], target)?
    .collect()
}

impl CommitWindow<'_> {
    pub(crate) fn position_links(
        &mut self,
        parent: i64,
        wait: &BusyWait<'_>,
    ) -> Result<(), RiftError> {
        if self.links_at == Some(parent) {
            return Ok(());
        }
        // The usual append already has the published tip's links. The seed
        // lock protects this lookup through the following prepare call.
        let current = self
            .view
            .read("check committed template references", |db| {
                let sql = format!(
                    "SELECT (SELECT generation FROM repo_commits WHERE scope=?1 AND selection=?2
                             ORDER BY position DESC LIMIT 1)=?3
                     AND NOT EXISTS(SELECT 1 FROM repo_template_edits WHERE root={ROOT})"
                );
                db.query_row(
                    &sql,
                    params![self.view.scope, self.view.selection, parent],
                    |row| row.get::<_, bool>(0),
                )
            })?;
        if !current {
            self.view
                .transaction("position committed template references", wait, |tx| {
                    self.view.restore_links(tx, parent, wait)
                })?;
        }
        self.links_at = Some(parent);
        Ok(())
    }

    /// The parent can still be private to this seed. Read its nearest version
    /// without touching the source payload.
    pub(crate) fn reading(
        &self,
        parent: i64,
        path: &ProjectPath,
    ) -> Result<Option<bool>, RiftError> {
        self.view
            .read("read committed template interpretation", |db| {
                db.prepare_cached(&format!(
                    "{} SELECT angular FROM picked WHERE source IS NOT NULL",
                    read::picked(None)
                ))?
                .query_row(params![parent, path.as_str()], |row| row.get(0))
                .optional()
            })
    }

    pub(crate) fn templates(
        &self,
        parent: i64,
        path: &ProjectPath,
    ) -> Result<Vec<ProjectPath>, RiftError> {
        self.view.read("read committed template references", |db| {
            templates(db, parent, path)
        })
    }

    /// Release the reader before checking this component's package. Resume
    /// after it only if the caller still needs another owner.
    pub(crate) fn next_owner(
        &self,
        path: &ProjectPath,
        after: &str,
    ) -> Result<Option<ProjectPath>, RiftError> {
        self.view.read("read committed template owner", |db| {
            db.prepare_cached(&format!(
                "SELECT component FROM repo_template_links WHERE root={ROOT}
                 AND manifest='' AND template=?3 AND component>?4 ORDER BY component LIMIT 1"
            ))?
            .query_row(
                params![self.view.scope, self.view.selection, path.as_str(), after],
                target,
            )
            .optional()
        })
    }

    pub(crate) fn crossing(&self, manifest: &ProjectPath) -> Result<Vec<ProjectPath>, RiftError> {
        self.view.read("read templates across a package boundary", |db| {
            db.prepare_cached(&format!(
                "SELECT DISTINCT template FROM repo_template_links WHERE root={ROOT} AND manifest=?3"
            ))?
            .query_map(params![self.view.scope, self.view.selection, manifest.as_str()],target)?
            .collect()
        })
    }
}

fn target(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProjectPath> {
    ProjectPath::new(row.get::<_, String>(0)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}
