//! Physical identities needed to reuse an installed source set.

use rift_core::FileStat;
use rift_server::{CalleeRoots, PackageCallee};
use std::path::{Path, PathBuf};

#[derive(Debug)]
pub(in crate::server) struct InstalledRecords {
    /// A vendored stub has no filesystem identity. Keep its exact runtime and selected tree.
    pub(super) embedded: Option<(PathBuf, Box<PackageCallee>)>,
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
            return Some(Self {
                embedded: Some((tree.to_owned(), Box::new(callee.clone()))),
                files: Vec::new(),
                absent: Vec::new(),
                roots: CalleeRoots::default(),
            });
        }
        let files = roots.package_file_stats(callee, &[tree], [callee.path()]);
        Some(Self {
            embedded: None,
            files: files.ok()?,
            absent: Vec::new(),
            roots: roots.target_roots(callee, &[tree]).ok()?,
        })
    }

    /// Whether these records hold each file of `other` as `other` does.
    pub(in crate::server) fn hold(&self, other: &Self) -> bool {
        self.same_runtime(other) && other.files.iter().all(|file| self.files.contains(file))
    }

    pub(in crate::server) fn current(&self) -> bool {
        if let Some((tree, callee)) = &self.embedded {
            return callee.captured_source_is_current(tree);
        }
        self.files.iter().all(|(path, stat)| {
            std::fs::metadata(path).is_ok_and(|metadata| FileStat::of(&metadata) == *stat)
        }) && self.absent.iter().all(|path| !path.is_file())
    }

    pub(in crate::server) fn same(&self, other: &Self) -> bool {
        self.same_runtime(other) && self.files == other.files && self.absent == other.absent
    }

    fn same_runtime(&self, other: &Self) -> bool {
        match (&self.embedded, &other.embedded) {
            (Some((tree, callee)), Some((root, target))) => {
                tree == root
                    && callee.captured_environment(tree) == target.captured_environment(root)
                    && callee.package() == target.package()
                    && callee.path() == target.path()
            }
            (None, None) => true,
            _ => false,
        }
    }

    pub(in crate::server) fn embedded(&self) -> bool {
        self.embedded.is_some()
    }

    pub(in crate::server) fn checkable(&self) -> bool {
        self.embedded() || !self.files.is_empty()
    }

    pub(in crate::server) fn first_path(&self) -> Option<&Path> {
        self.files.first().map(|(path, _)| path.as_path())
    }

    pub(in crate::server) fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            .saturating_add(self.roots.retained_bytes())
            .saturating_add(self.embedded.as_ref().map_or(0, |(tree, callee)| {
                tree.capacity().saturating_add(callee.retained_bytes())
            }))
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
