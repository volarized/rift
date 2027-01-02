//! Completed comparisons beside the repository index.

use rift_protocol::configuration::StoredAnswers;
use rift_protocol::read::{Pagination, ReadWarning, SearchHit, SearchResult};
use rift_server::{CommitComparison, CommitPage};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension as _, params};
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

const LAYOUT: &[&str] = &[
    "CREATE TABLE answers (id INTEGER PRIMARY KEY, inputs BLOB NOT NULL UNIQUE, total INTEGER NOT NULL, metadata BLOB NOT NULL, hits INTEGER)",
    "CREATE TABLE changes (answer INTEGER NOT NULL REFERENCES answers(id) ON DELETE CASCADE, position INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY(answer, position)) WITHOUT ROWID",
    "CREATE TABLE paths (answer INTEGER NOT NULL REFERENCES answers(id) ON DELETE CASCADE, path TEXT NOT NULL, position INTEGER NOT NULL, total INTEGER NOT NULL, PRIMARY KEY(answer, path)) WITHOUT ROWID",
    "CREATE TABLE hits (answer INTEGER NOT NULL REFERENCES answers(id) ON DELETE CASCADE, position INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY(answer, position)) WITHOUT ROWID",
];

fn private(path: &Path) -> io::Result<File> {
    let mut options = crate::election::server_file_options();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    let data = file.metadata()?;
    if !data.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if data.nlink() != 1 || data.uid() != nix::unistd::geteuid().as_raw() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if data.mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        // Windows inherits access rights from the state folder.
        let info = winapi_util::file::information(&file)?;
        if info.number_of_links() != 1
            || info.file_attributes() & u64::from(FILE_ATTRIBUTE_REPARSE_POINT) != 0
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(file)
}

fn path(root: &Path, create: bool) -> Option<PathBuf> {
    let index = rift_index::WorkspaceContentCache::repository_database_path(root).ok()??;
    let directory = index.parent()?;
    if create {
        fs::create_dir_all(directory).ok()?;
    }
    let metadata = directory.symlink_metadata().ok()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
        {
            return None;
        }
    }
    metadata.is_dir().then(|| directory.join("cache"))
}

fn database(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(std::time::Duration::ZERO)?;
    Ok(db)
}

fn files(path: &Path) -> io::Result<()> {
    for name in ["cache-journal", "cache-wal", "cache-shm", "cache"] {
        let file = path.with_file_name(name);
        if file.symlink_metadata().is_ok() {
            drop(private(&file)?);
        }
    }
    Ok(())
}

fn remove(path: &Path) -> io::Result<()> {
    files(path)?;
    if path.try_exists()? {
        // An external reader may be using the database without our file lock.
        if let Err(error) =
            database(path).and_then(|db| db.execute_batch("BEGIN EXCLUSIVE; ROLLBACK;"))
            && !matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            )
        {
            return Err(io::Error::other(error));
        }
    }
    for name in ["cache-journal", "cache-wal", "cache-shm", "cache"] {
        let file = path.with_file_name(name);
        if file.try_exists()? {
            drop(private(&file)?);
            fs::remove_file(file)?;
        }
    }
    Ok(())
}

/// Pruning cannot fail a history operation. A busy cache keeps the request
/// until the next reader or writer takes the lock.
pub(crate) fn prune(root: &Path) {
    if let Some(path) = path(root, false)
        && (path.exists() || path.with_extension("lock").exists())
        && private(&path.with_extension("prune")).is_ok()
    {
        let _ = Store::claim(path, 0);
    }
}

pub(crate) struct Store {
    path: PathBuf,
    limit: u64,
    pub(crate) generation: u64,
    lock: File,
}

impl Drop for Store {
    fn drop(&mut self) {
        // Prune may have arrived after the last check inside the transaction.
        if self.limit != 0
            && self.lock.unlock().is_ok()
            && self.path.with_extension("prune").exists()
        {
            let _ = Self::claim(self.path.clone(), 0);
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Comparison {
    pub(crate) change: CommitComparison,
    pub(crate) hits: Vec<SearchHit>,
}

pub(crate) struct Entry<'a> {
    db: &'a Connection,
    id: i64,
    total: u64,
    warnings: Vec<ReadWarning>,
    submodules: [rift_history::RecordedSubmodules; 2],
    hits: Option<u64>,
}

impl Entry<'_> {
    fn rows(
        &self,
        query: &str,
        (start, count): (u64, u64),
        ended: &dyn Fn() -> bool,
        mut add: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<()>,
    ) -> rusqlite::Result<bool> {
        let start = i64::try_from(start).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let count = i64::try_from(count).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let end = start
            .checked_add(count)
            .ok_or(rusqlite::Error::InvalidQuery)?;
        let mut query = self.db.prepare(query)?;
        let mut rows = query.query(params![self.id, start, count])?;
        for position in start..end {
            if ended() {
                return Ok(false);
            }
            let row = rows.next()?.ok_or(rusqlite::Error::InvalidQuery)?;
            if row.get::<_, i64>(0)? != position {
                return Err(rusqlite::Error::InvalidQuery);
            }
            add(row)?;
        }
        Ok(true)
    }
}

fn nonnegative(value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn window(page: &Pagination, total: u64) -> (u64, u64) {
    let start = (page.offset() as u64).min(total);
    (start, (total - start).min(page.max_results))
}

pub(crate) trait Page: Send + 'static {
    fn read(&mut self, entry: Entry<'_>, ended: &dyn Fn() -> bool) -> rusqlite::Result<bool>;
    fn select(&mut self, answer: &Comparison, ended: &dyn Fn() -> bool);
}

impl Page for CommitPage {
    fn select(&mut self, answer: &Comparison, _: &dyn Fn() -> bool) {
        CommitPage::select(self, &answer.change);
    }

    fn read(&mut self, entry: Entry<'_>, ended: &dyn Fn() -> bool) -> rusqlite::Result<bool> {
        const PAGE: &str = "SELECT position, body FROM changes
            WHERE answer = ?1 AND position >= ?2 ORDER BY position LIMIT ?3";
        let bounds = window(&self.pagination, entry.total);
        let hit = entry.rows(PAGE, bounds, ended, |row| {
            self.changes.push(body(row)?);
            Ok(())
        })?;
        self.pagination.total = entry.total;
        self.warnings = entry.warnings;
        self.submodules = entry.submodules;
        Ok(hit)
    }
}

fn body<T: serde::de::DeserializeOwned>(row: &rusqlite::Row<'_>) -> rusqlite::Result<T> {
    let bytes = row
        .get_ref(1)?
        .as_blob()
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    serde_json::from_slice(bytes).map_err(|_| rusqlite::Error::InvalidQuery)
}

pub(crate) struct SearchPage {
    pub(crate) root: PathBuf,
    pub(crate) paths: Option<rift_analysis::PathMatcher>,
    pub(crate) files: Option<Vec<String>>,
    pub(crate) source: bool,
    pub(crate) answer: SearchResult,
}

impl SearchPage {
    fn includes(&mut self, path: &str) -> bool {
        if let Some(paths) = &self.paths
            && !paths.includes(&self.root.join(path))
        {
            return false;
        }
        let page = &mut self.answer.pagination;
        let position = page.total;
        page.total += 1;
        position >= page.offset() as u64 && (self.answer.results.len() as u64) < page.max_results
    }

    fn push(&mut self, mut hit: SearchHit) {
        if !self.source {
            hit.source = None;
        }
        self.answer.results.push(hit);
    }

    fn finish(&mut self, mut warnings: Vec<ReadWarning>) {
        warnings.retain(|w| !matches!(w, ReadWarning::ManifestSyntax { .. }));
        self.answer.warnings = warnings;
        let page = &mut self.answer.pagination;
        *page = Pagination::new(page.page, page.max_results, page.total);
    }
}

impl Page for SearchPage {
    fn select(&mut self, answer: &Comparison, ended: &dyn Fn() -> bool) {
        self.answer.pagination.total = 0;
        self.answer.results.clear();
        for hit in &answer.hits {
            if ended() {
                return;
            }
            if let Some(path) = &hit.path
                && self.includes(&path.0)
            {
                self.push(hit.clone());
            }
        }
        self.finish(answer.change.warnings.clone());
    }

    fn read(&mut self, entry: Entry<'_>, ended: &dyn Fn() -> bool) -> rusqlite::Result<bool> {
        let Some(total) = entry.hits else {
            return Ok(false);
        };
        self.answer.results.clear();
        let page = &mut self.answer.pagination;
        let found = if self.paths.is_none() {
            page.total = total;
            let bounds = window(page, total);
            self.read_hits(&entry, bounds, None, ended)?
        } else {
            page.total = 0;
            self.read_paths(&entry, total, ended)?
        };
        self.finish(entry.warnings);
        Ok(found)
    }
}

// A name without a slash can match at any depth. Only plain rooted
// includes can go straight to their rows. The matcher still checks exclusions.
pub(crate) fn exact_files(params: &rift_protocol::read::SearchParams) -> Option<Vec<String>> {
    let include = &params.paths.as_ref()?.include;
    if include.is_empty()
        || include.iter().any(|pattern| {
            let text = &pattern.0;
            !text.contains('/')
                || text.starts_with(['!', '#'])
                || text.contains(['*', '?', '[', '{', '\\'])
                || text.trim_end() != text
        })
    {
        return None;
    }
    let mut paths: Vec<_> = include.iter().map(|pattern| pattern.0.clone()).collect();
    paths.sort_unstable();
    paths.dedup();
    Some(paths)
}

impl SearchPage {
    fn read_hits(
        &mut self,
        entry: &Entry<'_>,
        bounds: (u64, u64),
        path: Option<&str>,
        ended: &dyn Fn() -> bool,
    ) -> rusqlite::Result<bool> {
        const PAGE: &str = "SELECT position, body FROM hits
            WHERE answer = ?1 AND position >= ?2 ORDER BY position LIMIT ?3";
        entry.rows(PAGE, bounds, ended, |row| {
            let hit: SearchHit = body(row)?;
            if hit
                .path
                .as_ref()
                .is_none_or(|p| path.is_some_and(|expected| p.0 != expected))
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
            self.push(hit);
            Ok(())
        })
    }

    fn read_paths(
        &mut self,
        entry: &Entry<'_>,
        total: u64,
        ended: &dyn Fn() -> bool,
    ) -> rusqlite::Result<bool> {
        const ALL: &str = "SELECT path, position, total FROM paths WHERE answer=?1 ORDER BY path";
        const ONE: &str = "SELECT path, position, total FROM paths WHERE answer=?1 AND path=?2";
        let files = self.files.take();
        let mut query = entry.db.prepare(if files.is_some() { ONE } else { ALL })?;
        let mut visit = |row: &rusqlite::Row<'_>| {
            if ended() {
                return Ok(false);
            }
            let path = row
                .get_ref(0)?
                .as_str()
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
            if self
                .paths
                .as_ref()
                .is_some_and(|matcher| !matcher.includes(&self.root.join(path)))
            {
                return Ok(true);
            }
            let start = nonnegative(row.get(1)?)?;
            let count = nonnegative(row.get(2)?)?;
            let page = &mut self.answer.pagination;
            if count == 0 || count > total.saturating_sub(start) || count > total - page.total {
                return Err(rusqlite::Error::InvalidQuery);
            }
            let skip = (page.offset() as u64).saturating_sub(page.total).min(count);
            page.total += count;
            let take = (count - skip).min(page.max_results - self.answer.results.len() as u64);
            Ok(take == 0 || self.read_hits(entry, (start + skip, take), Some(path), ended)?)
        };
        if let Some(files) = files {
            for path in files {
                if ended() {
                    return Ok(false);
                }
                if let Some(row) = query.query(params![entry.id, path])?.next()?
                    && !visit(row)?
                {
                    return Ok(false);
                }
            }
        } else {
            let mut rows = query.query([entry.id])?;
            while let Some(row) = rows.next()? {
                if !visit(row)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

impl Store {
    pub(crate) fn open(root: &Path, settings: StoredAnswers) -> Option<Self> {
        if !settings.enabled {
            return None;
        }
        Self::claim(path(root, true)?, settings.size.bytes()).ok()
    }

    fn claim(path: PathBuf, limit: u64) -> io::Result<Self> {
        let mut lock = private(&path.with_extension("lock"))?;
        lock.try_lock()?;
        let mut bytes = [0; 8];
        if lock.metadata()?.len() != 0 {
            lock.read_exact(&mut bytes)?;
        }
        let mut generation = u64::from_le_bytes(bytes);
        let pending = path.with_extension("prune");
        if pending.try_exists()? {
            generation = generation.wrapping_add(1);
            lock.rewind()?;
            lock.write_all(&generation.to_le_bytes())?;
            remove(&path)?;
            fs::remove_file(pending)?;
        }
        Ok(Self {
            path,
            limit,
            generation,
            lock,
        })
    }

    fn connect(&self) -> rusqlite::Result<Option<Connection>> {
        let db = database(&self.path)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA foreign_keys=ON; PRAGMA mmap_size=0; PRAGMA cache_size=-512;")?;
        let stored = db
            .prepare(rift_index::LAYOUT_OBJECTS)?
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if stored.is_empty() {
            db.execute_batch("PRAGMA auto_vacuum=FULL;")?;
            for statement in LAYOUT {
                db.execute(statement, [])?;
            }
        } else if stored.len() != LAYOUT.len()
            || rift_index::stale_layout_drops(&stored, LAYOUT).is_some()
        {
            return Ok(None);
        }
        Ok(Some(db))
    }

    fn access<T>(&self, work: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> Option<T> {
        // SQLite opens only an already-created private file.
        drop(private(&self.path).ok()?);
        files(&self.path).ok()?;
        let result = self
            .connect()
            .and_then(|db| db.map(|mut db| work(&mut db)).transpose());
        match result {
            Ok(Some(value)) => Some(value),
            Err(error)
                if !matches!(
                    error.sqlite_error_code(),
                    Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
                ) && !matches!(error, rusqlite::Error::InvalidQuery) =>
            {
                None
            }
            _ => {
                remove(&self.path).ok()?;
                None
            }
        }
    }

    pub(crate) fn read(&self, key: &[u8], page: &mut impl Page, ended: &dyn Fn() -> bool) -> bool {
        self.access(|db| {
            self.trim(db, ended)?;
            let db: &Connection = db;
            let found = db
                .query_row(
                    "SELECT id, total, metadata, hits FROM answers WHERE inputs = ?1",
                    [key],
                    |row| {
                        let bytes = row
                            .get_ref(2)?
                            .as_blob()
                            .map_err(|_| rusqlite::Error::InvalidQuery)?;
                        let (warnings, submodules) = serde_json::from_slice(bytes)
                            .map_err(|_| rusqlite::Error::InvalidQuery)?;
                        let entry = Entry {
                            db,
                            id: row.get(0)?,
                            total: nonnegative(row.get(1)?)?,
                            warnings,
                            submodules,
                            hits: row.get::<_, Option<i64>>(3)?.map(nonnegative).transpose()?,
                        };
                        for (path, commit) in entry.submodules.iter().flatten() {
                            if rift_core::ProjectPath::new(path.clone()).is_err()
                                || !rift_protocol::revision::is_commit_id(commit)
                            {
                                return Err(rusqlite::Error::InvalidQuery);
                            }
                        }
                        Ok(entry)
                    },
                )
                .optional()?;
            let Some(entry) = found else {
                return Ok(false);
            };
            page.read(entry, ended)
        })
        .unwrap_or(false)
    }

    pub(crate) fn write(
        &self,
        generation: u64,
        key: &[u8],
        answer: &Comparison,
        ended: &dyn Fn() -> bool,
    ) {
        if generation != self.generation || key.len() as u64 >= self.limit || ended() {
            return;
        }
        self.access(|db| {
            let mut buffer = Bounded {
                remaining: self.limit.saturating_sub(key.len() as u64),
                bytes: Vec::new(),
            };
            let change = &answer.change;
            let metadata = (&change.warnings, &change.submodules);
            if serde_json::to_writer(&mut buffer, &metadata).is_err() || ended() {
                return Ok(());
            }
            let mut tx = db.transaction()?;
            tx.execute(
                "INSERT OR REPLACE INTO answers(inputs,total,metadata) VALUES (?1,?2,?3)",
                params![key, change.changes.len().cast_signed(), buffer.bytes],
            )?;
            let id = tx.last_insert_rowid();
            let mut insert = tx.prepare("INSERT INTO changes VALUES (?1,?2,?3)")?;
            for (position, row) in change.changes.iter().enumerate() {
                buffer.bytes.clear();
                if ended() || serde_json::to_writer(&mut buffer, row).is_err() {
                    return Ok(());
                }
                insert.execute(params![id, position.cast_signed(), buffer.bytes])?;
            }
            drop(insert);
            // Changes can fit on their own even when the source excerpts do not.
            // Roll back the optional rows and any evictions they caused together.
            let optional = tx.savepoint()?;
            if self.write_hits(&optional, id, &answer.hits, &mut buffer, ended)? {
                optional.commit()?;
            } else {
                optional.finish()?;
                self.trim(&tx, ended)?;
            }
            if !ended() && !self.path.with_extension("prune").exists() {
                tx.commit()?;
            }
            Ok(())
        });
    }

    fn write_hits(
        &self,
        db: &Connection,
        id: i64,
        hits: &[SearchHit],
        buffer: &mut Bounded,
        ended: &dyn Fn() -> bool,
    ) -> rusqlite::Result<bool> {
        // A source excerpt takes at least its own length in the stored row.
        // Avoid filling the journal when the excerpts alone exceed the budget.
        let mut remaining = buffer.remaining;
        for hit in hits {
            let bytes = hit.source.as_ref().map_or(0, String::len) as u64;
            if ended() || bytes > remaining {
                return Ok(false);
            }
            remaining -= bytes;
        }
        let mut paths = db.prepare("INSERT INTO paths VALUES (?1,?2,?3,?4)")?;
        let mut insert = db.prepare("INSERT INTO hits VALUES (?1,?2,?3)")?;
        let mut start = 0usize;
        // The comparison supplies consecutive hits in project path order.
        for group in hits.chunk_by(|a, b| a.path == b.path) {
            let Some(path) = &group[0].path else {
                return Ok(false);
            };
            paths.execute(params![
                id,
                path.0,
                start.cast_signed(),
                group.len().cast_signed()
            ])?;
            for hit in group {
                buffer.bytes.clear();
                if ended() || serde_json::to_writer(&mut *buffer, hit).is_err() {
                    return Ok(false);
                }
                insert.execute(params![id, start.cast_signed(), buffer.bytes])?;
                start += 1;
            }
        }
        db.execute(
            "UPDATE answers SET hits=?2 WHERE id=?1",
            params![id, start.cast_signed()],
        )?;
        // Account for SQLite pages as well as serialized bytes.
        self.trim(db, ended)?;
        db.query_row(
            "SELECT EXISTS (SELECT 1 FROM answers WHERE id=?1)",
            [id],
            |row| row.get(0),
        )
    }

    fn trim(&self, db: &Connection, ended: &dyn Fn() -> bool) -> rusqlite::Result<()> {
        const OCCUPIED: &str = "SELECT (page_count - freelist_count) * page_size FROM pragma_page_count, pragma_freelist_count, pragma_page_size";
        while !ended()
            && db.query_row(OCCUPIED, [], |row| row.get::<_, i64>(0))? > self.limit.cast_signed()
        {
            if db.execute(
                "DELETE FROM answers WHERE id=(SELECT min(id) FROM answers)",
                [],
            )? == 0
            {
                break;
            }
        }
        Ok(())
    }
}

struct Bounded {
    remaining: u64,
    bytes: Vec<u8>,
}
impl io::Write for Bounded {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self
            .remaining
            .checked_sub(bytes.len() as u64)
            .ok_or(io::ErrorKind::FileTooLarge)?;
        self.bytes.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::change::{ChangeSelection, ContributionChange};
    use rift_protocol::configuration::ByteSize;
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn answer(count: usize) -> Comparison {
        let change: ContributionChange = serde_json::from_value(serde_json::json!({
            "kind": "added",
            "after": {"source":"rift://source?namespace=local&path=lib.rs#0-12"}
        }))
        .expect("declaration");
        Comparison {
            change: CommitComparison {
                changes: vec![change; count],
                complete: true,
                ..Default::default()
            },
            hits: Vec::new(),
        }
    }

    fn stored_hit(path: &str, source: &str) -> SearchHit {
        serde_json::from_value(serde_json::json!({
            "hit": {"target": "file", "size": source.len()},
            "path": path, "source": source, "matched_by": ["change"]
        }))
        .expect("search hit")
    }

    fn search_page(
        root: &Path,
        include: &[&str],
        page: u64,
    ) -> Result<SearchPage, rift_error::RiftError> {
        let params: rift_protocol::read::SearchParams = serde_json::from_value(serde_json::json!({
            "change": {"from":{"revision":"baseline"}, "to":{"revision":"HEAD"}},
            "paths": {"include": include}, "page": page, "max_results": 1
        }))
        .expect("search parameters");
        let (pagination, paths) = CommitPage::search(root, &params, rift_server::SearchRows::Page)?;
        Ok(SearchPage {
            root: root.to_owned(),
            paths,
            files: exact_files(&params),
            source: true,
            answer: SearchResult {
                text_revisions: Vec::new(),
                view: None,
                revision: None,
                results: Vec::new(),
                pagination,
                warnings: Vec::new(),
            },
        })
    }

    #[test]
    fn stored_answers_keep_changes_when_hits_with_source_exceed_the_budget() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        let settings = StoredAnswers {
            enabled: true,
            size: ByteSize::from_bytes(1 << 20),
        };
        let open = || Store::open(root, settings).ok_or("cache");
        let mut rows = answer(32);
        // The second set exceeds the budget only after JSON escapes its newlines.
        for source in ["x".repeat(64 << 10), "\n".repeat(24 << 10)] {
            let store = open()?;
            rows.hits = vec![stored_hit("lib.rs", &source); 32];
            store.write(store.generation, b"pair", &rows, &|| false);
            drop(store);
            let store = open()?;
            let mut page = CommitPage::change(&ChangeSelection {
                max_results: Some(1),
                ..Default::default()
            })?;
            assert!(store.read(b"pair", &mut page, &|| false));
            assert_eq!(page.pagination.total, 32);
            assert_eq!(page.changes, rows.change.changes[..1]);
            assert!(store.path.metadata()?.len() <= settings.size.bytes());
            // Missing search rows must trigger a search, even on a page that would fit.
            assert!(!store.read(b"pair", &mut search_page(root, &[], 1)?, &|| false));
        }
        let store = open()?;
        rows.hits.clear();
        store.write(store.generation, b"pair", &rows, &|| false);
        let mut empty = search_page(root, &[], 1)?;
        assert!(store.read(b"pair", &mut empty, &|| false));
        assert_eq!(empty.answer.pagination.total, 0);
        Ok(())
    }

    #[test]
    fn stored_answers_seek_to_a_filtered_page_without_visiting_other_hits() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        rift_history::fixture::init(root);
        let store = Store::open(root, StoredAnswers::default()).ok_or("cache")?;
        let mut rows = answer(1);
        for at in 0..1000 {
            rows.hits
                .push(stored_hit(&format!("src/{at:04}.rs"), "other"));
        }
        rows.hits.extend([
            stored_hit("src/one.rs", "first"),
            stored_hit("src/one.rs", "second"),
            stored_hit("tests/one.rs", "third"),
        ]);
        store.write(store.generation, b"pair", &rows, &|| false);
        let mut page = search_page(root, &["src/one.rs"], 2)?;
        let visits = std::cell::Cell::new(0);
        assert!(store.read(b"pair", &mut page, &|| {
            visits.set(visits.get() + 1);
            false
        }));
        assert_eq!(page.answer.pagination.total, 2);
        assert_eq!(page.answer.results, rows.hits[1001..1002]);
        assert!(visits.get() < 10, "{} row checks for one hit", visits.get());
        for include in [
            vec!["one.rs"],
            vec!["**/one.rs"],
            vec!["tests/one.rs", "src/one.rs", "tests/one.rs"],
        ] {
            let mut page = search_page(root, &include, 3)?;
            assert!(store.read(b"pair", &mut page, &|| false));
            assert_eq!(page.answer.pagination.total, 3);
            assert_eq!(page.answer.results, rows.hits[1002..]);
        }
        Ok(())
    }

    #[test]
    fn stored_answers_require_a_repository() -> TestResult {
        let root = tempfile::tempdir()?;
        assert!(Store::open(root.path(), StoredAnswers::default()).is_none());
        rift_history::fixture::init(root.path());
        let store = Store::open(root.path(), StoredAnswers::default()).ok_or("cache")?;
        assert_eq!(
            store.path,
            root.path().canonicalize()?.join(".git/.rift/cache")
        );
        Ok(())
    }

    #[test]
    fn stored_answers_keep_the_newest_pages_and_rebuild_a_damaged_row() -> TestResult {
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        let settings = StoredAnswers {
            enabled: true,
            size: ByteSize::from_bytes(1 << 20),
        };
        let store = Store::open(root.path(), settings).ok_or("cache")?;
        let mut answer = answer(3000);
        answer.change.submodules[0].insert("vendor/child".to_owned(), "a".repeat(40));
        answer.change.submodules[1].insert("vendor/child".to_owned(), "b".repeat(40));
        let read = |key: &[u8], page| -> Result<bool, rift_error::RiftError> {
            let mut selected = CommitPage::change(&ChangeSelection {
                page,
                max_results: Some(1),
                ..Default::default()
            })?;
            let hit = store.read(key, &mut selected, &|| false);
            if hit {
                assert_eq!(selected.submodules, answer.change.submodules);
            }
            Ok(hit)
        };
        Connection::open(&store.path)?.execute("CREATE TABLE answers (other TEXT)", [])?;
        assert!(!read(b"old", 1)?);
        for key in ["one", "two", "three", "four"] {
            store.write(store.generation, key.as_bytes(), &answer, &|| false);
        }
        assert!(store.path.metadata()?.len() <= settings.size.bytes());
        assert!(!read(b"one", 1)?);
        assert!(read(b"four", 1)?);
        Connection::open(&store.path)?
            .execute("UPDATE changes SET body=x'ff' WHERE position=1", [])?;
        assert!(read(b"four", 1)?);
        assert!(!read(b"four", 2)?);
        store.write(store.generation, b"four", &answer, &|| false);
        assert!(read(b"four", 2)?);
        Connection::open(&store.path)?.execute("DELETE FROM changes WHERE position=0", [])?;
        assert!(!read(b"four", 1)?, "position one cannot fill position zero");
        assert!(!read(b"four", 2)?, "the damaged entry was discarded");
        let mut budget = Bounded {
            remaining: 4,
            bytes: Vec::new(),
        };
        assert!(serde_json::to_writer(&mut budget, &answer.change.changes).is_err());
        assert!(budget.bytes.len() <= 4);
        Ok(())
    }

    #[tokio::test]
    async fn served_prune_clears_stored_comparisons() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        rift_history::fixture::init(&root);
        fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
        rift_history::fixture::commit_all(&root, "beacon");
        let open = || Store::open(&root, StoredAnswers::default()).ok_or("cache");
        let store = open()?;
        let generation = store.generation;
        let mut page = CommitPage::change(&ChangeSelection::default())?;
        store.write(generation, b"pair", &answer(1), &|| false);
        assert!(store.read(b"pair", &mut page, &|| false));
        drop(store);
        let lanes = crate::blocking::WorkerLanes::isolated(1);
        crate::index_management::prune_served(
            &lanes.read,
            std::sync::Arc::new(crate::storage::WorkspaceIdentity::open(&root)?),
            tokio_util::sync::CancellationToken::new(),
            crate::index_prune::PruneJob::for_test(),
        )
        .await?;
        let store = open()?;
        assert_ne!(store.generation, generation);
        assert!(!store.read(b"pair", &mut page, &|| false));
        Ok(())
    }

    #[test]
    fn stored_answers_prune_survives_contention_and_rejects_earlier_writes() -> TestResult {
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        let open = || Store::open(root.path(), StoredAnswers::default());
        let held = open().ok_or("owner")?;
        let generation = held.generation;
        held.write(generation, b"one", &answer(2), &|| false);
        let other = Connection::open(&held.path)?;
        other.execute_batch("BEGIN EXCLUSIVE")?;
        let mut page = CommitPage::change(&ChangeSelection::default())?;
        assert!(!held.read(b"one", &mut page, &|| false));
        held.write(generation, b"two", &answer(2), &|| false);
        assert!(open().is_none());
        prune(root.path());
        drop(held);
        assert!(open().is_none());
        other.execute_batch("ROLLBACK")?;
        assert_eq!(
            other.query_row("SELECT count(*) FROM answers", [], |row| row
                .get::<_, i64>(0))?,
            1
        );
        drop(other);
        let current = open().ok_or("next owner")?;
        assert_ne!(generation, current.generation);
        current.write(generation, b"one", &answer(2), &|| false);
        assert!(!current.read(b"one", &mut page, &|| false));
        Ok(())
    }

    #[test]
    fn stored_answers_writer_finishes_a_concurrent_prune() -> TestResult {
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        let store = Store::open(root.path(), StoredAnswers::default()).ok_or("cache")?;
        let path = store.path.clone();
        let during_write = || {
            if path.exists() {
                prune(root.path());
            }
            false
        };
        store.write(store.generation, b"old", &answer(1), &during_write);
        let db = Connection::open(&path)?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM answers", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        drop(db);
        drop(store);
        assert!(!path.try_exists()?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn stored_answers_only_access_private_regular_files() -> TestResult {
        use std::os::unix::fs::{MetadataExt as _, symlink};
        let root = tempfile::tempdir()?;
        rift_history::fixture::init(root.path());
        let store = Store::open(root.path(), StoredAnswers::default()).ok_or("cache")?;
        store.write(store.generation, b"key", &answer(1), &|| false);
        assert_eq!(store.path.metadata()?.mode() & 0o777, 0o600);
        fs::remove_file(&store.path)?;
        let other = root.path().join("other");
        fs::write(&other, "kept")?;
        for link in [false, true] {
            if link {
                symlink(&other, &store.path)?;
            } else {
                fs::hard_link(&other, &store.path)?;
            }
            store.write(store.generation, b"key", &answer(1), &|| false);
            assert_eq!(fs::read_to_string(&other)?, "kept");
            assert!(store.path.symlink_metadata().is_ok());
            fs::remove_file(&store.path)?;
        }
        Ok(())
    }
}
