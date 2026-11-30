use std::collections::{BTreeMap, BTreeSet};
use std::sync::PoisonError;

use rift_core::FileDigest;
use rift_error::RiftError;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};

use super::{
    GenerationChange, GenerationFile, GenerationHead, PublishResult, RepositoryView, field,
};
use crate::repository_content::{open_connection, storage_error};

struct File<'a> {
    source: Option<FileDigest>,
    lexical: Option<FileDigest>,
    semantic: Option<FileDigest>,
    payload: Option<GenerationFile<'a>>,
}

struct Delta<'a> {
    paths: BTreeMap<&'a str, File<'a>>,
    request: [u8; 32],
}

impl<'a> Delta<'a> {
    fn new(
        view: &RepositoryView,
        base: Option<i64>,
        revision: &str,
        commit: Option<&str>,
        changes: &[GenerationChange<'a>],
    ) -> Result<Self, RiftError> {
        let mut paths = BTreeMap::new();
        for change in changes {
            let file = File {
                source: change.file.map(|file| {
                    file.source_digest
                        .unwrap_or_else(|| FileDigest::of(file.source.as_bytes()))
                }),
                lexical: change
                    .file
                    .and_then(|file| file.lexical.map(FileDigest::of)),
                semantic: change
                    .file
                    .and_then(|file| file.semantic.map(FileDigest::of)),
                payload: change.file,
            };
            if paths.insert(change.path.as_str(), file).is_some() {
                return Err(storage_error(
                    &view.store.path,
                    "publish generation",
                    "repeated changed path",
                ));
            }
        }
        let mut hash = Sha256::new();
        field(&mut hash, revision.as_bytes());
        hash.update(base.unwrap_or_default().to_le_bytes());
        hash.update([u8::from(commit.is_some())]);
        field(&mut hash, commit.unwrap_or_default().as_bytes());
        for (path, file) in &paths {
            field(&mut hash, path.as_bytes());
            hash.update([u8::from(file.payload.is_some_and(|file| file.executable))]);
            for digest in [
                file.source,
                file.lexical,
                file.semantic,
                file.payload.and_then(|value| value.lexical_context),
            ] {
                hash.update([u8::from(digest.is_some())]);
                if let Some(digest) = digest {
                    hash.update(digest.as_bytes());
                }
            }
        }
        Ok(Self {
            paths,
            request: hash.finalize().into(),
        })
    }

    fn write(&self, tx: &Transaction<'_>, generation: i64) -> rusqlite::Result<()> {
        rift_tracing::traced!(
            component = "index",
            operation = "index.repository_payload_write",
            { self.write_payloads(tx) }
        )?;
        let mut change = tx.prepare_cached("INSERT INTO repo_paths(generation,path,source,executable,lexical,semantic) VALUES(?1,?2,?3,?4,?5,?6)")?;
        let mut lexical_context = tx.prepare_cached(
            "INSERT INTO repo_lexical_contexts(generation,path,context) VALUES(?1,?2,?3)",
        )?;
        for (path, file) in &self.paths {
            change.execute(params![
                generation,
                path,
                file.source.as_ref().map(FileDigest::as_bytes),
                file.payload.is_some_and(|file| file.executable),
                file.lexical.as_ref().map(FileDigest::as_bytes),
                file.semantic.as_ref().map(FileDigest::as_bytes)
            ])?;
            if let Some(context) = file.payload.and_then(|value| value.lexical_context) {
                lexical_context.execute(params![generation, path, context.as_bytes()])?;
            }
        }
        Ok(())
    }

    fn write_payloads(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        const LARGE_PAYLOAD_BYTES: usize = 64 * 1024;
        let mut present = tx.prepare_cached("SELECT 1 FROM repo_payloads WHERE digest=?1")?;
        let mut put = tx.prepare_cached(
            "INSERT INTO repo_payloads(digest,bytes) VALUES(?1,?2) ON CONFLICT(digest) DO NOTHING",
        )?;
        let mut payloads = BTreeMap::new();
        for file in self.paths.values() {
            if let Some(value) = file.payload {
                for (digest, bytes) in [
                    (file.source, Some(value.source.as_bytes())),
                    (file.lexical, value.lexical),
                    (file.semantic, value.semantic),
                ] {
                    if let Some((digest, bytes)) = digest.zip(bytes) {
                        payloads.entry(digest).or_insert(bytes);
                    }
                }
            }
        }
        // Digest order follows the primary key, keeping nearby writes on the same pages.
        for (digest, bytes) in payloads {
            if bytes.len() < LARGE_PAYLOAD_BYTES || !present.exists([digest.as_bytes()])? {
                put.execute(params![digest.as_bytes(), bytes])?;
            }
        }
        Ok(())
    }
}

impl RepositoryView {
    /// Atomically publishes file replacements relative to `base` if `expected` is current.
    ///
    /// # Errors
    /// Returns a database error for invalid ancestry, repeated paths or a failed transaction.
    pub fn publish(
        &self,
        expected: Option<i64>,
        base: Option<i64>,
        revision: &str,
        commit: Option<&str>,
        changes: &[GenerationChange<'_>],
    ) -> Result<PublishResult, RiftError> {
        self.publish_with(expected, base, revision, commit, changes, |_, _| Ok(()))
    }

    /// Writes derived rows through `apply` in the transaction that advances this checkout.
    /// A stale publication or retry of the current publication does not invoke `apply`.
    /// A base removed by concurrent compaction returns [`PublishResult::Conflict`].
    ///
    /// # Errors
    /// Any database or callback error rolls back the entire publication.
    pub fn publish_with(
        &self,
        expected: Option<i64>,
        base: Option<i64>,
        revision: &str,
        commit: Option<&str>,
        changes: &[GenerationChange<'_>],
        apply: impl FnOnce(&Transaction<'_>, i64) -> rusqlite::Result<()>,
    ) -> Result<PublishResult, RiftError> {
        let delta = Delta::new(self, base, revision, commit, changes)?;
        self.transaction("publish checkout generation", |tx| {
            let current = self.current(tx)?;
            if let Some(head) = &current {
                let already: bool = tx.query_row(
                    "SELECT request=?2 FROM repo_generations WHERE id=?1",
                    params![head.id, delta.request],
                    |row| row.get(0),
                )?;
                if already {
                    return Ok(PublishResult::Published(head.clone()));
                }
            }
            if current.map(|head| head.id) != expected {
                return Ok(PublishResult::Conflict);
            }
            if let Some(base) = base
                && !self.base_exists(tx, base)?
            {
                // A former checkout head may have been folded since the caller selected it.
                return Ok(PublishResult::Conflict);
            }
            let generation = self.add(tx, base, revision, commit, &delta)?;
            apply(tx, generation.id)?;
            tx.execute(
                "INSERT INTO repo_views(scope,registration,generation) VALUES(?1,?2,?3)
                ON CONFLICT(scope,registration) DO UPDATE SET generation=excluded.generation",
                params![self.scope, self.registration, generation.id],
            )?;
            Ok(PublishResult::Published(generation))
        })
    }

    /// Retains the immutable file inventory of one Git commit for this project and policy.
    /// Repeated imports of the same commit return its existing generation.
    ///
    /// # Errors
    /// Returns a database error if a parent belongs to another policy or the write fails.
    pub fn publish_commit(
        &self,
        oid: &str,
        parent: Option<i64>,
        changes: &[GenerationChange<'_>],
    ) -> Result<GenerationHead, RiftError> {
        if let Some(head) = self.commit(oid)? {
            return Ok(head);
        }
        let delta = Delta::new(self, parent, oid, Some(oid), changes)?;
        self.transaction("publish commit generation", |tx| {
            if let Some(head) = self.committed(tx, oid)? {
                return Ok(head);
            }
            if let Some(parent) = parent {
                self.require_scope(tx, parent)?;
            }
            let new = self.add(tx, parent, oid, Some(oid), &delta)?;
            tx.execute(
                "INSERT INTO repo_commits(scope,oid,generation) VALUES(?1,?2,?3)",
                params![self.scope, oid, new.id],
            )?;
            Ok(new)
        })
    }

    /// Releases commits outside the retained set for this project and policy. Checkouts
    /// can continue to inherit their rows, including after compaction.
    ///
    /// # Errors
    /// Returns a database error if retention cannot be updated atomically.
    pub fn retain_commits(&self, keep: &BTreeSet<String>) -> Result<usize, RiftError> {
        self.transaction("retain commit generations", |tx| {
            let removed = {
                let mut stmt = tx.prepare("SELECT oid FROM repo_commits WHERE scope=?1")?;
                let mut removed = Vec::new();
                for oid in stmt.query_map([self.scope], |r| r.get::<_, String>(0))? {
                    let oid = oid?;
                    if !keep.contains(&oid) {
                        removed.push(oid);
                    }
                }
                removed
            };
            let mut delete = tx.prepare("DELETE FROM repo_commits WHERE scope=?1 AND oid=?2")?;
            for oid in &removed {
                delete.execute(params![self.scope, oid])?;
            }
            Ok(removed.len())
        })
    }

    fn transaction<T>(
        &self,
        operation: &'static str,
        write: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Result<T, RiftError> {
        let _turn = rift_tracing::traced!(
            component = "index",
            operation = "index.repository_writer_wait",
            {
                self.store
                    .writer
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
            }
        );
        let result = || {
            const WRITE_CACHE_KIB: i64 = 24 * 1024;
            let mut db = open_connection(&self.store.path, false)?;
            db.pragma_update(None, "cache_size", -WRITE_CACHE_KIB)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = write(&tx)?;
            rift_tracing::traced!(
                component = "index",
                operation = "index.repository_wal_commit",
                { tx.commit() }
            )?;
            Ok(result)
        };
        result().map_err(|error: rusqlite::Error| storage_error(&self.store.path, operation, error))
    }

    fn add(
        &self,
        tx: &Transaction<'_>,
        base: Option<i64>,
        revision: &str,
        commit: Option<&str>,
        delta: &Delta<'_>,
    ) -> rusqlite::Result<GenerationHead> {
        tx.execute("INSERT INTO repo_generations(scope,parent,revision,git_commit,request) VALUES(?1,?2,?3,?4,?5)",params![self.scope,base,revision,commit,delta.request])?;
        let id = tx.last_insert_rowid();
        rift_tracing::traced!(
            component = "index",
            operation = "index.repository_delta_write",
            paths = delta.paths.len(),
            { delta.write(tx, id) }
        )?;
        Ok(GenerationHead {
            id,
            revision: revision.to_owned(),
            commit: commit.map(str::to_owned),
        })
    }

    pub(super) fn base_exists(&self, db: &Connection, id: i64) -> rusqlite::Result<bool> {
        use rusqlite::OptionalExtension as _;
        let in_scope = db
            .query_row(
                "SELECT scope=?1 FROM repo_generations WHERE id=?2",
                params![self.scope, id],
                |row| row.get::<_, bool>(0),
            )
            .optional()?;
        match in_scope {
            Some(false) => Err(rusqlite::Error::InvalidParameterName(
                "generation belongs to another scope".into(),
            )),
            Some(true) => Ok(true),
            None => Ok(false),
        }
    }

    pub(crate) fn require_scope(&self, db: &Connection, id: i64) -> rusqlite::Result<()> {
        if self.base_exists(db, id)? {
            Ok(())
        } else {
            Err(rusqlite::Error::QueryReturnedNoRows)
        }
    }
}
