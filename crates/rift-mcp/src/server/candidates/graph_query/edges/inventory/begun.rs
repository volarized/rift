//! What a read about many files has learned, kept until a question reads it to its end.
//!
//! The first read of a large project can take longer than a question may last. The next
//! question about the same then asks only about the files that are left.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use rift_core::{FileStat, ProjectPath};
use rift_protocol::read::ReadWarning;
use rift_server::{CalleeRoots, EngineInventory, PackageCallee};
use tokio::time::Instant;

use super::cache::InventoryKey;

/// Most records the answers of one question hold, and most that those kept from earlier
/// questions hold together, each file charged one more. Past it the reads nobody went on with
/// for the longest are released, and a read that is larger alone keeps no further file.
const BEGUN_RECORDS_MAX: usize = 200_000;

/// What the language server answered about one file.
#[derive(Debug)]
pub(super) struct AnsweredFile {
    pub(super) inventory: EngineInventory,
    /// One target in each installed file the answers lead to, with the stat record of that
    /// file. It is `None` for a target that no installed file holds.
    installed: Vec<(PackageCallee, Option<FileStat>)>,
    records: usize,
}

impl AnsweredFile {
    /// Whether the installed files the answers lead to are unchanged, so that the positions in
    /// them still name the same.
    pub(super) fn is_current(&self, stats: &InstalledStats, at: (&CalleeRoots, &Path)) -> bool {
        self.installed
            .iter()
            .all(|(target, stat)| stats.of(target, at) == *stat)
    }
}

/// The stat records of installed files, each read once for a question.
#[derive(Debug)]
pub(super) struct InstalledStats {
    /// When the question began.
    began: SystemTime,
    read: Mutex<BTreeMap<String, Option<FileStat>>>,
}

impl InstalledStats {
    fn of(&self, target: &PackageCallee, (roots, tree): (&CalleeRoots, &Path)) -> Option<FileStat> {
        let document = target.document()?.as_str();
        let mut read = lock(&self.read);
        if let Some(stat) = read.get(document) {
            return *stat;
        }
        let stats = roots.package_stats(target, &[tree], [target.path()]);
        let stat = stats.ok().and_then(|stats| stats.first().copied());
        read.insert(document.to_owned(), stat);
        stat
    }

    /// `inventory` as an answer to keep. `None` for one the language server gave before it was
    /// done, and for one that leads to an installed file changed since the question began.
    pub(super) fn answered(
        &self,
        inventory: &EngineInventory,
        at: (&CalleeRoots, &Path),
    ) -> Option<AnsweredFile> {
        if !is_final(inventory) {
            return None;
        }
        let mut targets = BTreeMap::new();
        for package in &inventory.packages {
            if let Some(document) = package.target.document() {
                targets.entry(document.as_str()).or_insert(&package.target);
            }
        }
        let mut installed = Vec::with_capacity(targets.len());
        for target in targets.into_values() {
            let stat = self.of(target, at);
            let modified = stat.and_then(|stat| stat.modified);
            if modified.is_some_and(|modified| modified >= self.began) {
                return None;
            }
            installed.push((target.clone(), stat));
        }
        Some(AnsweredFile {
            inventory: inventory.clone(),
            installed,
            records: records_of(inventory),
        })
    }
}

/// Whether the language server was done when it gave `inventory`.
fn is_final(inventory: &EngineInventory) -> bool {
    let references = inventory.references.iter();
    let warnings = references.flat_map(|(_, answer)| &answer.edge_warnings);
    !warnings.chain(&inventory.warnings).any(|warning| {
        matches!(
            warning,
            ReadWarning::EngineAnalysisUnavailable { .. }
                | ReadWarning::CapabilityUnavailable { .. }
                | ReadWarning::EngineReadinessUnconfirmed { .. }
        )
    })
}

/// How many records `inventory` holds, and one for its file.
fn records_of(inventory: &EngineInventory) -> usize {
    let references = inventory.references.iter();
    references
        .map(|(_, answer)| answer.edges.len().saturating_add(answer.occurrences.len()))
        .chain([
            inventory.packages.len(),
            inventory.types.len(),
            inventory.heritage.len(),
        ])
        .fold(1, usize::saturating_add)
}

type AnsweredFiles = BTreeMap<ProjectPath, Arc<AnsweredFile>>;

/// The answers a question has: those kept from earlier ones, and its own.
#[derive(Debug)]
pub(super) struct Answers {
    pub(super) known: AnsweredFiles,
    pub(super) stats: Arc<InstalledStats>,
    learned: Mutex<Learned>,
}

/// The answers one question got, or those kept for one read.
#[derive(Debug, Default)]
pub(super) struct Learned {
    files: AnsweredFiles,
    records: usize,
    /// Whether an answer was left out because of [`BEGUN_RECORDS_MAX`].
    is_over: bool,
    /// When a question last kept an answer about a file that had none.
    kept: Option<Instant>,
}

impl Learned {
    /// Adds `answer` about the file at `path`, unless that is more than the bound admits.
    fn push(&mut self, path: ProjectPath, answer: Arc<AnsweredFile>) {
        let earlier = self.files.get(&path).map_or(0, |held| held.records);
        let records = (self.records - earlier).saturating_add(answer.records);
        if records > BEGUN_RECORDS_MAX {
            self.is_over = true;
            return;
        }
        self.records = records;
        self.files.insert(path, answer);
    }
}

impl Answers {
    fn new(known: AnsweredFiles) -> Self {
        let stats = InstalledStats {
            began: SystemTime::now(),
            read: Mutex::default(),
        };
        Self {
            known,
            stats: Arc::new(stats),
            learned: Mutex::default(),
        }
    }

    /// Notes what the language server answered about the file at `path`.
    pub(super) fn push(&self, path: ProjectPath, answer: AnsweredFile) {
        lock(&self.learned).push(path, Arc::new(answer));
    }

    /// Takes what the language server answered so far. The caller then compares the files of
    /// the project before it keeps this, so that no answer is newer than the comparison.
    pub(super) fn take(&self) -> Learned {
        std::mem::take(&mut *lock(&self.learned))
    }
}

/// The reads of one publication that no question has read to their end, the one a question went
/// on with last at the end.
#[derive(Debug, Default)]
pub(super) struct BegunReads(Mutex<Vec<(InventoryKey, Learned)>>);

impl BegunReads {
    /// What a question about `key` starts with. `None` when it keeps nothing: for a read of
    /// calls, because how many of them are confirmed depends on the time the question had, and
    /// where the installed packages cannot be compared.
    pub(super) fn answers(&self, key: &InventoryKey) -> Option<Answers> {
        if key.selection.calls || !key.installation.is_comparable() {
            return None;
        }
        let reads = lock(&self.0);
        let held = reads.iter().find(|(held, _)| held == key);
        let known = held.map(|(_, read)| read.files.clone());
        Some(Answers::new(known.unwrap_or_default()))
    }

    /// Keeps `learned` for the next question about `key`. The caller has compared the files of
    /// the project with the publication since the language server gave the last answer in it.
    pub(super) fn keep(&self, key: &InventoryKey, learned: Learned) {
        if self.add(key, learned) {
            rift_tracing::warn!(
                component = "edges",
                records_max = BEGUN_RECORDS_MAX,
                "a read of the project is too large to keep all it learned, so the next question \
                 asks the language server about the other files again"
            );
        }
    }

    /// Adds `learned` to the read of `key`, and tells whether an answer was left out.
    fn add(&self, key: &InventoryKey, learned: Learned) -> bool {
        let mut reads = lock(&self.0);
        // What was read for other installed packages answers no question any more.
        reads.retain(|(held, _)| held.installation == key.installation);
        let position = reads.iter().position(|(held, _)| held == key);
        let mut read = position.map_or_else(Learned::default, |at| reads.remove(at).1);
        read.is_over = learned.is_over;
        let earlier = read.files.len();
        for (path, answer) in learned.files {
            read.push(path, answer);
        }
        if read.files.len() > earlier {
            read.kept = Some(Instant::now());
        }
        let mut held: usize = reads.iter().map(|(_, other)| other.records).sum();
        while held.saturating_add(read.records) > BEGUN_RECORDS_MAX {
            held -= reads.remove(0).1.records;
        }
        let is_over = read.is_over;
        reads.push((key.clone(), read));
        is_over
    }

    /// Whether a question kept an answer at `start` or later, which the next one starts with.
    pub(super) fn has_grown_since(&self, start: Instant) -> bool {
        let reads = lock(&self.0);
        let mut kept = reads.iter().filter_map(|(_, read)| read.kept);
        kept.any(|kept| kept >= start)
    }

    /// Releases what is kept for `key`, whose read is remembered as a whole.
    pub(super) fn release(&self, key: &InventoryKey) {
        lock(&self.0).retain(|(held, _)| held != key);
    }
}

#[cfg(test)]
impl BegunReads {
    pub(super) fn clear(&self) {
        lock(&self.0).clear();
    }

    /// How many answers about a file are kept.
    pub(super) fn files(&self) -> usize {
        lock(&self.0).iter().map(|(_, read)| read.files.len()).sum()
    }
}

fn lock<Held>(mutex: &Mutex<Held>) -> MutexGuard<'_, Held> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use rift_error::RiftError;
    use rift_protocol::read::SymbolAddress;
    use rift_server::{EngineInventorySelection, ReferenceSites};

    use super::super::cache::InventoryAsked;
    use super::super::installation::Installation;
    use super::*;

    fn key(asked: InventoryAsked) -> InventoryKey {
        InventoryKey {
            selection: EngineInventorySelection {
                calls: false,
                references: false,
                reference_sites: ReferenceSites::Uses,
                types: rift_search::sparql::TypeSelection::default(),
                enclosing: false,
                occurrences: None,
                batch_inputs: 4,
            },
            asked,
            installation: Installation::without_packages(),
        }
    }

    fn inventory(warnings: Vec<ReadWarning>) -> EngineInventory {
        EngineInventory {
            calls: Vec::new(),
            references: Vec::new(),
            types: Vec::new(),
            heritage: Vec::new(),
            warnings,
            packages: Vec::new(),
        }
    }

    /// Answers about files, each of so many records.
    fn learned(files: &[(&str, usize)]) -> Result<Learned, RiftError> {
        let mut learned = Learned::default();
        for (path, records) in files {
            let answer = AnsweredFile {
                inventory: inventory(Vec::new()),
                installed: Vec::new(),
                records: *records,
            };
            learned.push(ProjectPath::new(*path)?, Arc::new(answer));
        }
        Ok(learned)
    }

    #[test]
    fn unfinished_reads_are_held_up_to_a_bound() -> Result<(), RiftError> {
        const HALF: usize = BEGUN_RECORDS_MAX / 2;

        let begun = BegunReads::default();
        let first = key(InventoryAsked::Project);
        let second = key(InventoryAsked::Inferring);
        let address = SymbolAddress::parse("rift://symbol/rust/fixture#Held")?;
        let third = key(InventoryAsked::Incoming(address));
        assert!(!begun.add(&first, learned(&[("a.ts", HALF)])?));
        assert!(!begun.add(&second, learned(&[("a.ts", HALF)])?));
        // The same file takes no more room, and `second` is now the one left alone longer.
        assert!(!begun.add(&first, learned(&[("a.ts", HALF)])?));
        assert_eq!(begun.files(), 2);

        let files = |key: &InventoryKey| begun.answers(key).map(|answers| answers.known.len());
        assert!(!begun.add(&third, learned(&[("a.ts", 1)])?));
        assert_eq!(files(&first), Some(1));
        assert_eq!(files(&second), Some(0));
        assert_eq!(files(&third), Some(1));

        // A read that is larger alone keeps what the bound admits, and tells so.
        assert!(!begun.add(&third, learned(&[("b.ts", HALF)])?));
        let start = Instant::now() + std::time::Duration::from_nanos(1);
        assert!(begun.add(&third, learned(&[("c.ts", HALF)])?));
        assert!(!begun.has_grown_since(start), "nothing more is kept");
        assert_eq!(files(&first), Some(0));
        assert_eq!(files(&third), Some(2));
        assert!(learned(&[("a.ts", HALF), ("b.ts", HALF), ("c.ts", 1)])?.is_over);

        begun.release(&third);
        assert_eq!(begun.files(), 0);
        Ok(())
    }

    #[test]
    fn only_the_answer_of_a_language_server_that_was_done_is_kept() {
        let detail = || "still loading".to_owned();
        assert!(is_final(&inventory(Vec::new())));
        for warning in [
            ReadWarning::EngineAnalysisUnavailable {
                language: None,
                detail: detail(),
            },
            ReadWarning::EngineReadinessUnconfirmed {
                processes: vec!["typescript".to_owned()],
                detail: detail(),
            },
        ] {
            assert!(!is_final(&inventory(vec![warning])));
        }
    }

    #[test]
    fn a_read_of_calls_starts_anew() {
        let mut calls = key(InventoryAsked::Project);
        calls.selection.calls = true;
        assert!(BegunReads::default().answers(&calls).is_none());
    }
}
