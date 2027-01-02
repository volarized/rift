//! Each commit keeps what its components name. A separate index of the
//! active links belongs to the seed writer alone. It can advance through
//! private commits without exposing a partial window to history readers.

use std::collections::{BTreeMap, BTreeSet};

use rift_analysis::FrameworkContext;
use rift_core::ProjectPath;
use rift_error::RiftError;
use rusqlite::{Connection, OptionalExtension as _, Transaction, params};

use super::{BusyWait, CommitWindow, PendingSave, RepositoryView, next_turn, read};
use crate::revision::SEED_BATCH_FILES;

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
    pub(crate) fn has_edits(&self) -> bool {
        !(self.removed.is_empty() && self.components.is_empty() && self.inherited.is_empty())
    }

    /// Clear old links before adding any for the same component. Count links
    /// individually, even when many components name just one template.
    pub(crate) fn take_edits(&mut self, limit: usize) -> Self {
        let mut batch = Self::default();
        for _ in 0..limit {
            if let Some(component) = self.removed.pop_first() {
                batch.removed.insert(component);
            } else if let Some(mut entry) = self.components.first_entry() {
                let owner = entry
                    .get_mut()
                    .pop_first()
                    .expect("a template has a component");
                batch
                    .components
                    .entry(entry.key().clone())
                    .or_default()
                    .insert(owner);
                if entry.get().is_empty() {
                    entry.remove();
                }
            } else if let Some((path, angular)) = self.inherited.pop_first() {
                batch.inherited.insert(path, angular);
            } else {
                break;
            }
        }
        batch
    }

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
        if !self.removed.is_empty() || !self.components.is_empty() {
            let root = view.root_id(tx)?;
            let mut note =
                tx.prepare_cached("INSERT OR IGNORE INTO repo_template_edits VALUES(?1,?2)")?;
            clear_links(tx, root, &self.removed, wait)?;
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

fn clear_links(
    tx: &Transaction<'_>,
    root: i64,
    components: &BTreeSet<ProjectPath>,
    wait: &BusyWait<'_>,
) -> rusqlite::Result<()> {
    let mut note = tx.prepare_cached("INSERT OR IGNORE INTO repo_template_edits VALUES(?1,?2)")?;
    let mut clear =
        tx.prepare_cached("DELETE FROM repo_template_links WHERE root=?1 AND component=?2")?;
    for component in components {
        wait.check()?;
        note.execute(params![root, component.as_str()])?;
        clear.execute(params![root, component.as_str()])?;
    }
    Ok(())
}

impl RepositoryView {
    fn root_id(&self, db: &Connection) -> rusqlite::Result<i64> {
        db.query_row(
            &format!("SELECT {ROOT}"),
            params![self.scope, self.selection],
            |row| row.get(0),
        )
    }

    /// Rewind from the published tip. Limit paths before filtering so a
    /// commit with few components also gives the writer back between files.
    async fn note_replaced(
        &self,
        parent: i64,
        cancelled: &impl Fn() -> bool,
        between: &mut impl PendingSave,
    ) -> Result<(), RiftError> {
        let newer = self.read("read replaced commits", |db| {
            db.prepare_cached(
                "SELECT generation FROM repo_commits WHERE scope=?1 AND selection=?2
                 AND position>(SELECT position FROM repo_commits WHERE generation=?3)",
            )?
            .query_map(params![self.scope, self.selection, parent], |row| {
                row.get::<_, i64>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
        })?;
        for generation in newer {
            let mut after = String::new();
            loop {
                let more = self.transaction("note replaced components", &BusyWait::new(cancelled), |tx| {
                    let root = self.root_id(tx)?;
                    let mut paths = tx.prepare_cached(
                        "SELECT path FROM repo_paths WHERE generation=?1 AND path>?2 ORDER BY path LIMIT ?3"
                    )?;
                    let mut note = tx.prepare_cached(
                        "INSERT OR IGNORE INTO repo_template_edits SELECT ?1,?2
                         WHERE EXISTS(SELECT 1 FROM repo_component_templates WHERE path=?2)"
                    )?;
                    let mut count = 0;
                    let limit = i64::try_from(SEED_BATCH_FILES).map_err(|_| rusqlite::Error::InvalidQuery)?;
                    for path in paths.query_map(params![generation, after, limit], |row| row.get::<_, String>(0))? {
                        after = path?;
                        note.execute(params![root, after])?;
                        count += 1;
                    }
                    Ok(count == SEED_BATCH_FILES)
                })?;
                next_turn(between).await?;
                if !more {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Keep the edit log until publication. If another attempt starts from
    /// a different parent it must revisit even the links already restored.
    fn restore_links(
        &self,
        tx: &Transaction<'_>,
        parent: i64,
        after: &mut String,
        wait: &BusyWait<'_>,
    ) -> rusqlite::Result<bool> {
        let root = self.root_id(tx)?;
        let mut clear =
            tx.prepare_cached("DELETE FROM repo_template_links WHERE root=?1 AND component=?2")?;
        let mut edits = tx.prepare_cached(
            "SELECT component FROM repo_template_edits WHERE root=?1 AND component>?2
             ORDER BY component LIMIT ?3",
        )?;
        let mut count = 0;
        let limit = i64::try_from(SEED_BATCH_FILES).map_err(|_| rusqlite::Error::InvalidQuery)?;
        for component in edits.query_map(params![root, after.as_str(), limit], target)? {
            wait.check()?;
            let component = component?;
            clear.execute(params![root, component.as_str()])?;
            for template in templates(tx, parent, &component)? {
                link(tx, root, &component, &template)?;
            }
            component.as_str().clone_into(after);
            count += 1;
        }
        Ok(count == SEED_BATCH_FILES)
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
    pub(crate) fn clear_components(
        &self,
        components: &BTreeSet<ProjectPath>,
        wait: &BusyWait<'_>,
    ) -> Result<(), RiftError> {
        self.view
            .transaction("remove replaced component links", wait, |tx| {
                clear_links(tx, self.view.root_id(tx)?, components, wait)
            })
    }

    pub(crate) async fn position_links(
        &mut self,
        parent: i64,
        cancelled: &impl Fn() -> bool,
        between: &mut impl PendingSave,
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
            self.view.note_replaced(parent, cancelled, between).await?;
            let mut after = String::new();
            loop {
                let more = {
                    let wait = BusyWait::new(cancelled);
                    self.view.transaction(
                        "position committed template references",
                        &wait,
                        |tx| self.view.restore_links(tx, parent, &mut after, &wait),
                    )?
                };
                if !more {
                    break;
                }
                next_turn(between).await?;
            }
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

    /// Read one page in component order. A component in the same directory
    /// always qualifies, so no later owner needs to be read.
    pub(crate) fn owners(
        &self,
        path: &ProjectPath,
        after: &str,
        limit: usize,
    ) -> Result<Vec<ProjectPath>, RiftError> {
        self.view.read("read committed template owners", |db| {
            let mut query = db.prepare_cached(&format!(
                "SELECT component FROM repo_template_links WHERE root={ROOT}
                 AND manifest='' AND template=?3 AND component>?4 ORDER BY component LIMIT ?5"
            ))?;
            let limit = i64::try_from(limit).map_err(|_| rusqlite::Error::InvalidQuery)?;
            let mut owners = Vec::new();
            for entry in query.query_map(
                params![
                    self.view.scope,
                    self.view.selection,
                    path.as_str(),
                    after,
                    limit
                ],
                target,
            )? {
                let owner = entry?;
                let local = FrameworkContext::separating_manifests(&owner, path)
                    .next()
                    .is_none();
                owners.push(owner);
                if local {
                    break;
                }
            }
            Ok(owners)
        })
    }

    /// Replacing the complete tree clears the links of the previous tree.
    /// The seed lock keeps this list stable until our next batch removes them.
    pub(crate) fn old_components(&self, limit: usize) -> Result<BTreeSet<ProjectPath>, RiftError> {
        self.view.read("read replaced components", |db| {
            let limit = i64::try_from(limit).map_err(|_| rusqlite::Error::InvalidQuery)?;
            db.prepare_cached(&format!(
                "SELECT DISTINCT component FROM repo_template_links
                 WHERE root={ROOT} ORDER BY component LIMIT ?3"
            ))?
            .query_map(params![self.view.scope, self.view.selection, limit], target)?
            .collect()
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
