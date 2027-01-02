//! Physical identities needed to reuse an installed source set.

use rift_core::FileStat;
use rift_server::{CalleeRoots, PackageCallee};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(in crate::server) struct InstalledRecords {
    pub(super) files: Vec<(PathBuf, FileStat)>,
    pub(super) absent: Vec<PathBuf>,
    pub(in crate::server) roots: CalleeRoots,
}

impl InstalledRecords {
    /// The one installed file that holds the position of `callee`. The file is not read, and a
    /// target without a readable installed file has none.
    pub(in crate::server) fn of_file(
        callee: &PackageCallee,
        roots: &CalleeRoots,
        tree: &Path,
    ) -> Option<Self> {
        if callee.captured_source().is_some() {
            return None;
        }
        let files = roots.package_file_stats(callee, &[tree], [callee.path()]);
        Some(Self {
            files: files.ok()?,
            absent: Vec::new(),
            roots: roots.target_roots(callee, &[tree]).ok()?,
        })
    }

    /// Whether these records hold each file of `other` as `other` does.
    pub(in crate::server) fn hold(&self, other: &Self) -> bool {
        other.files.iter().all(|file| self.files.contains(file))
    }

    pub(in crate::server) fn current(&self) -> bool {
        self.files.iter().all(|(path, stat)| {
            std::fs::metadata(path).is_ok_and(|metadata| FileStat::of(&metadata) == *stat)
        }) && self.absent.iter().all(|path| !path.is_file())
    }

    pub(in crate::server) fn same(&self, other: &Self) -> bool {
        self.files == other.files && self.absent == other.absent
    }

    pub(in crate::server) fn physical(&self) -> bool {
        !self.files.is_empty()
    }

    pub(in crate::server) fn first_path(&self) -> Option<&Path> {
        self.files.first().map(|(path, _)| path.as_path())
    }

    pub(in crate::server) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.roots.retained_bytes())
            .saturating_add(
                self.files
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(PathBuf, FileStat)>()),
            )
            .saturating_add(
                self.absent
                    .capacity()
                    .saturating_mul(std::mem::size_of::<PathBuf>()),
            )
            .saturating_add(
                self.files
                    .iter()
                    .map(|(path, _)| path.capacity())
                    .chain(self.absent.iter().map(PathBuf::capacity))
                    .fold(0, usize::saturating_add),
            )
    }
}
