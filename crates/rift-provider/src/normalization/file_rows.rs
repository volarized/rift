//! Directory of positional rows by the source file that states them.
//!
//! A graph and a static resolution keep their rows in one whole-repository order. This
//! directory names, for each source file, the runs of positions its rows hold, so a reader
//! takes one file's rows as borrowed slices, and an overlay reads the rows of its base's
//! unshadowed files in place and adds its own.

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

/// One run of consecutive row positions that one file states in one layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayeredRun<'a> {
    /// The layer whose rows the positions name.
    pub layer: RowLayer,
    /// The file that states the rows, absent for rows no source file states.
    pub unit: Option<&'a SourceUnitId>,
    /// Positions in the layer's whole-repository row order.
    pub rows: Range<usize>,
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

    /// Reads this directory as an overlay over `base`: every run of this directory in
    /// file order, then the runs of each base file this directory does not hold and
    /// `hidden` does not name. `hidden` answers for the paths the overlay shadows and the
    /// base files an overlay change invalidates. Rows no file states follow their layer's
    /// files.
    pub fn layered<'a>(
        &'a self,
        base: &'a Self,
        hidden: impl Fn(&SourceUnitId) -> bool + 'a,
    ) -> impl Iterator<Item = LayeredRun<'a>> {
        let run = |layer, unit| {
            move |rows: &Range<usize>| LayeredRun {
                layer,
                unit,
                rows: rows.clone(),
            }
        };
        let own = self
            .files
            .iter()
            .flat_map(move |(unit, runs)| runs.iter().map(run(RowLayer::Overlay, Some(unit))))
            .chain(self.unfiled.iter().map(run(RowLayer::Overlay, None)));
        let under = base
            .files
            .iter()
            .filter(move |(unit, _)| !self.files.contains_key(*unit) && !hidden(unit))
            .flat_map(move |(unit, runs)| runs.iter().map(run(RowLayer::Base, Some(unit))))
            .chain(base.unfiled.iter().map(run(RowLayer::Base, None)));
        own.chain(under)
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

    use super::{FileRuns, LayeredRun, RowLayer};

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

    #[test]
    fn layered_read_skips_exactly_the_shadowed_file() {
        let (a, b, c, d) = (
            unit("src/a.rs"),
            unit("src/b.rs"),
            unit("src/c.rs"),
            unit("src/d.rs"),
        );
        let base = FileRuns::of([Some(&a), Some(&a), Some(&b), Some(&b), Some(&b), Some(&c)]);
        // The overlay restates `b` and adds `d`.
        let overlay = FileRuns::of([Some(&b), Some(&d), Some(&d)]);

        let read = overlay
            .layered(&base, |unit| *unit == b)
            .collect::<Vec<_>>();

        let run = |layer, unit, rows| LayeredRun {
            layer,
            unit: Some(unit),
            rows,
        };
        assert_eq!(
            read,
            [
                run(RowLayer::Overlay, &b, 0..1),
                run(RowLayer::Overlay, &d, 1..3),
                run(RowLayer::Base, &a, 0..2),
                run(RowLayer::Base, &c, 5..6),
            ]
        );
        let base_rows = read
            .iter()
            .filter(|run| run.layer == RowLayer::Base)
            .map(|run| run.rows.len())
            .sum::<usize>();
        let shadowed = base
            .file(&b)
            .iter()
            .map(std::ops::Range::len)
            .sum::<usize>();
        assert_eq!(base_rows, base.rows() - shadowed);
    }

    #[test]
    fn deleted_file_hides_its_base_rows_without_an_overlay_row() {
        let (a, b) = (unit("src/a.rs"), unit("src/b.rs"));
        let base = FileRuns::of([Some(&a), None, Some(&b)]);
        let overlay = FileRuns::default();

        let read = overlay
            .layered(&base, |unit| *unit == a)
            .map(|run| (run.unit.cloned(), run.rows))
            .collect::<Vec<_>>();

        assert_eq!(read, [(Some(b), 2..3), (None, 1..2)]);
    }
}
