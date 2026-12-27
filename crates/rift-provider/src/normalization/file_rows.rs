//! Directory of positional rows by the source file that states them.
//!
//! A graph and a static resolution keep their rows in one whole-repository order. This
//! directory names, for each source file, the runs of positions its rows hold, so a reader
//! takes one file's rows as borrowed slices.

use std::collections::BTreeMap;
use std::ops::Range;

use rift_core::SourceUnitId;

/// The layer a run of rows is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowLayer {
    /// The index that holds only the files that differ from its base.
    Overlay,
    /// The index the overlay is built on.
    Base,
}

/// Row positions by source file, in file order, each file's runs in row order.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileRuns {
    files: BTreeMap<SourceUnitId, Vec<Range<usize>>>,
    unfiled: Vec<Range<usize>>,
    rows: usize,
}

impl FileRuns {
    /// Partitions rows by the file each one names, in the order given. Consecutive rows
    /// of one file make one run, so rows already grouped by file take one run per file.
    #[must_use]
    pub fn of<'a>(units: impl IntoIterator<Item = Option<&'a SourceUnitId>>) -> Self {
        let mut runs = Self::default();
        let mut open: Option<(Option<&'a SourceUnitId>, usize)> = None;
        for (position, unit) in units.into_iter().enumerate() {
            runs.rows = position + 1;
            match open {
                Some((current, _)) if current == unit => {}
                Some((current, start)) => {
                    runs.close(current, start..position);
                    open = Some((unit, position));
                }
                None => open = Some((unit, position)),
            }
        }
        if let Some((current, start)) = open {
            runs.close(current, start..runs.rows);
        }
        runs
    }

    fn close(&mut self, unit: Option<&SourceUnitId>, rows: Range<usize>) {
        match unit {
            Some(unit) => match self.files.get_mut(unit) {
                Some(runs) => runs.push(rows),
                None => {
                    self.files.insert(unit.clone(), vec![rows]);
                }
            },
            None => self.unfiled.push(rows),
        }
    }

    /// Number of rows the directory covers.
    #[must_use]
    pub const fn rows(&self) -> usize {
        self.rows
    }

    /// Number of files that state at least one row.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// The runs of one file in row order, empty when the file states no row.
    #[must_use]
    pub fn file(&self, unit: &SourceUnitId) -> &[Range<usize>] {
        self.files.get(unit).map_or(&[], Vec::as_slice)
    }

    /// Every file with its runs, in file order.
    pub fn files(&self) -> impl Iterator<Item = (&SourceUnitId, &[Range<usize>])> {
        self.files
            .iter()
            .map(|(unit, runs)| (unit, runs.as_slice()))
    }

    /// The runs of rows no source file states.
    #[must_use]
    pub fn unfiled(&self) -> &[Range<usize>] {
        &self.unfiled
    }

    /// Bytes this directory holds on the heap.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        let run = std::mem::size_of::<Range<usize>>();
        let files = rift_protocol::btree_material_bytes::<SourceUnitId, Vec<Range<usize>>>(
            self.files.len(),
        );
        self.files
            .values()
            .chain(std::iter::once(&self.unfiled))
            .fold(files, |bytes, runs| {
                bytes.saturating_add(runs.capacity().saturating_mul(run))
            })
    }
}

#[cfg(test)]
mod tests {
    use rift_core::{ProjectPath, SourceUnitId};

    use super::FileRuns;

    fn unit(path: &str) -> SourceUnitId {
        SourceUnitId::for_project(&ProjectPath::new(path).expect("path")).expect("unit")
    }

    #[test]
    fn rows_keep_their_order_within_each_file() {
        let (a, b) = (unit("src/a.rs"), unit("src/b.rs"));
        let rows = [Some(&b), Some(&b), Some(&a), None, Some(&b)];
        let runs = FileRuns::of(rows);

        assert_eq!(runs.rows(), 5);
        assert_eq!(runs.file_count(), 2);
        assert_eq!(runs.file(&a), std::slice::from_ref(&(2..3)));
        assert_eq!(runs.file(&b), &[0..2, 4..5]);
        assert_eq!(runs.unfiled(), std::slice::from_ref(&(3..4)));
        assert!(runs.file(&unit("src/c.rs")).is_empty());
        let files = runs.files().map(|(unit, _)| unit).collect::<Vec<_>>();
        assert_eq!(files, [&a, &b]);
    }
}
