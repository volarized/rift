//! Disk absence checks shared by skipped files in one comparison.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Remembers existing ancestors and the outermost missing path beneath each one.
pub(super) struct MissingFolders<'a> {
    root: &'a Path,
    pub(super) repository: std::cell::OnceCell<Option<rift_history::Repository>>,
    folders: BTreeMap<PathBuf, bool>,
}

impl<'a> MissingFolders<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self {
            root,
            repository: std::cell::OnceCell::new(),
            folders: BTreeMap::new(),
        }
    }

    pub(super) fn absent(&mut self, path: &str) -> bool {
        let root = self.root;
        self.absent_with(path, |relative| {
            std::fs::symlink_metadata(root.join(relative))
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
    }

    fn absent_with(&mut self, path: &str, mut missing_at: impl FnMut(&Path) -> bool) -> bool {
        let mut relative = PathBuf::new();
        for component in Path::new(path).components() {
            relative.push(component);
            if let Some(&missing) = self.folders.get(&relative) {
                if missing {
                    return true;
                }
                continue;
            }
            let missing = missing_at(&relative);
            if relative != Path::new(path) || missing {
                self.folders.insert(relative.clone(), missing);
            }
            if missing {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_file_lookups_share_the_outermost_missing_folder() {
        for existing in [false, true] {
            let mut folders = MissingFolders::new(Path::new("."));
            let mut lookups = 0;
            for file in 0..100_000 {
                let folder = if existing { file / 100 } else { 0 };
                let path = format!("folder{folder}/file{file}.py");
                assert!(folders.absent_with(&path, |relative| {
                    lookups += 1;
                    !existing || relative.extension().is_some()
                }));
            }
            assert_eq!(lookups, if existing { 101_000 } else { 1 });
        }
    }
}
