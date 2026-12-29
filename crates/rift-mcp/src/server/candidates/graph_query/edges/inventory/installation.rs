//! Where the packages of a project are installed, and what tells that this changed.
//!
//! An answer of a language server can depend on an installed file that it does not name, so an
//! answer is kept only while the same packages are installed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use rift_core::{FileStat, ProjectPath};
use rift_dependency::{InstallLocation, PROJECT_ENVIRONMENT_DIRECTORY, PROJECT_ENVIRONMENT_MARKER};
use rift_server::ReadService;

/// Most files and folders whose stat records are compared.
const COMPARED_MAX: usize = 4_096;
/// Most folders of linked packages that are listed.
const LISTED_MAX: usize = 4_096;
/// How long a change must be over before an answer is kept: a language server that watches the
/// installed files itself can still answer from the old ones right after it.
const SETTLED_AFTER: Duration = Duration::from_secs(5);

/// The manifest beside which a Node package manager installs.
const NODE_MANIFEST: &str = "package.json";
/// The folder it installs into.
const NODE_FOLDER: &str = "node_modules";
/// What the package managers write into that folder beside the packages: the folder with the
/// packages the others are links to, or the file that lists what is installed.
const NODE_INSTALLER_ENTRIES: [&str; 8] = [
    ".bun",
    ".deno",
    ".modules.yaml",
    ".package-lock.json",
    ".pnpm",
    ".store",
    ".yarn-integrity",
    ".yarn-state.yml",
];
/// The folders of a linked package that hold no file of its own.
const FOREIGN_FOLDERS: [&str; 2] = [NODE_FOLDER, ".git"];
/// The extensions of the files a TypeScript language server reads types from.
const TYPESCRIPT_EXTENSIONS: [&str; 4] = ["ts", "tsx", "mts", "cts"];

/// The packages that were installed when a question first asked for them.
///
/// Two readings are equal when each place has the same stat record and the embedded Python
/// engine has met no changed file. A reading that cannot be compared is equal to itself alone,
/// so what is read under it serves its own question.
#[derive(Clone, Debug)]
pub(crate) struct Installation(Arc<Reading>);

#[derive(Debug, Default)]
struct Reading {
    places: Places,
    /// The state of the files the embedded Python engine reads, those of installed packages
    /// among them.
    python_files: Option<u64>,
    uncompared: Option<Uncompared>,
}

/// Why a reading cannot be compared with another one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Uncompared {
    /// A place changed less than [`SETTLED_AFTER`] ago.
    Recent,
    /// More than [`COMPARED_MAX`] files and folders.
    Compared,
    /// More than [`LISTED_MAX`] folders of linked packages.
    Listed,
}

impl PartialEq for Installation {
    fn eq(&self, other: &Self) -> bool {
        let is_same = Arc::ptr_eq(&self.0, &other.0);
        let is_compared = self.is_comparable() && other.is_comparable();
        let is_equal = self.0.python_files == other.0.python_files
            && self.0.places.stats == other.0.places.stats;
        is_same || (is_compared && is_equal)
    }
}

impl Eq for Installation {}

impl Installation {
    /// The packages installed for the project `reads` serves, with the state `python_files` of
    /// the files the embedded Python engine reads.
    ///
    /// Blocks for one stat record for each place, one listing for each `node_modules` and each
    /// scope in it, one link for each linked package, and one listing for each folder of a
    /// package linked from outside every `node_modules`.
    pub(super) fn read(reads: &ReadService, python_files: Option<u64>) -> Self {
        let index = reads.workspace_index();
        let root = index.root();
        let files = index.files().map(rift_index::IndexedFile::path);
        let texts = index.text_files().map(rift_index::TextSourceFile::path);
        let mut folders = BTreeSet::from([root.to_path_buf()]);
        for path in files.chain(texts) {
            let path = Path::new(path.as_str());
            if path.file_name().is_some_and(|name| name == NODE_MANIFEST) {
                folders.extend(root.join(path).parent().map(Path::to_path_buf));
            }
        }
        let installed = reads.dependency_context().install_folders();
        let mut environments: BTreeSet<_> = installed
            .filter_map(|folder| {
                let InstallLocation::ImportRoot { site_packages, .. } = &folder.location else {
                    return None;
                };
                Some(site_packages.clone())
            })
            .collect();
        let environment = root.join(PROJECT_ENVIRONMENT_DIRECTORY);
        environments.insert(environment.join(PROJECT_ENVIRONMENT_MARKER));
        environments.extend(rift_server::project_site_packages(root));
        // The index follows the files it serves itself.
        let is_served = |path: &Path| {
            let path = path.strip_prefix(root).ok().and_then(project_path);
            path.is_some_and(|path| index.file(&path).is_some() || index.text_file(&path).is_some())
        };
        let places = (folders, environments);
        Self::of(places, python_files, &is_served, SystemTime::now())
    }

    fn of(
        (folders, environments): (
            impl IntoIterator<Item = PathBuf>,
            impl IntoIterator<Item = PathBuf>,
        ),
        python_files: Option<u64>,
        is_served: &dyn Fn(&Path) -> bool,
        now: SystemTime,
    ) -> Self {
        let mut places = Places::default();
        let uncompared = match places.fill(folders, environments, is_served) {
            Ok(()) => places.has_changed_since(now).then_some(Uncompared::Recent),
            Err(bound) => Some(bound),
        };
        Self(Arc::new(Reading {
            places,
            python_files,
            uncompared,
        }))
    }

    /// Whether what is read under this installation can serve a later question.
    pub(super) fn is_comparable(&self) -> bool {
        self.0.uncompared.is_none()
    }

    /// The bound this installation is over, and what it counts.
    pub(super) fn exceeded(&self) -> Option<(usize, &'static str)> {
        match self.0.uncompared? {
            Uncompared::Recent => None,
            Uncompared::Compared => Some((COMPARED_MAX, "installed files and folders")),
            Uncompared::Listed => Some((LISTED_MAX, "folders of linked packages")),
        }
    }

    /// The installation of a project without a package.
    #[cfg(test)]
    pub(super) fn without_packages() -> Self {
        Self(Arc::default())
    }
}

/// The places whose change tells that other packages are installed.
#[derive(Debug, Default)]
struct Places {
    /// The stat record of each place, `None` where nothing stands. The record of a link is
    /// that of the file or folder it leads to.
    ///
    /// The record of a folder changes when an entry is added, removed or replaced, and stays
    /// when a file further down is written.
    stats: BTreeMap<PathBuf, Option<FileStat>>,
    /// The folders of linked packages that were listed.
    listed: BTreeSet<PathBuf>,
}

impl Places {
    /// Notes `environments`, and `node_modules` in each of `folders`.
    fn fill(
        &mut self,
        folders: impl IntoIterator<Item = PathBuf>,
        environments: impl IntoIterator<Item = PathBuf>,
        is_served: &dyn Fn(&Path) -> bool,
    ) -> Result<(), Uncompared> {
        for environment in environments {
            self.note(environment)?;
        }
        for folder in folders {
            let modules = folder.join(NODE_FOLDER);
            if self.note(modules.clone())? {
                self.note_packages(&modules, is_served)?;
            }
        }
        Ok(())
    }

    /// Notes what the package managers keep in `modules`, its scopes and its linked packages.
    fn note_packages(
        &mut self,
        modules: &Path,
        is_served: &dyn Fn(&Path) -> bool,
    ) -> Result<(), Uncompared> {
        for entry in entries(modules) {
            let name = entry.file_name();
            let name = name.to_str().unwrap_or_default();
            if name.starts_with('@') {
                // The packages of a scope stand in a folder of their own.
                self.note(entry.path())?;
                for entry in entries(&entry.path()) {
                    self.note_linked(&entry, is_served)?;
                }
            } else if NODE_INSTALLER_ENTRIES.contains(&name) {
                self.note(entry.path())?;
            } else {
                self.note_linked(&entry, is_served)?;
            }
        }
        Ok(())
    }

    /// Notes the manifest and the types of the package `entry` leads to, when it is a link to a
    /// folder outside every `node_modules`: a package of the workspace, or one at a local path.
    /// The package can be built again in place.
    fn note_linked(
        &mut self,
        entry: &std::fs::DirEntry,
        is_served: &dyn Fn(&Path) -> bool,
    ) -> Result<(), Uncompared> {
        if !entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
            return Ok(());
        }
        let link = entry.path();
        // Most links lead to a package that the package manager keeps, and say so themselves.
        if std::fs::read_link(&link).is_ok_and(|target| is_installed(&target)) {
            return Ok(());
        }
        let Ok(package) = link.canonicalize() else {
            self.note(link)?;
            return Ok(());
        };
        if is_installed(&package) {
            return Ok(());
        }
        let mut unread = vec![package];
        while let Some(folder) = unread.pop() {
            if self.listed.contains(&folder) {
                continue;
            }
            if self.listed.len() >= LISTED_MAX {
                return Err(Uncompared::Listed);
            }
            for entry in entries(&folder) {
                let path = entry.path();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    let name = entry.file_name();
                    if !FOREIGN_FOLDERS.iter().any(|foreign| name == *foreign) {
                        unread.push(path);
                    }
                } else if (is_typescript(&path) || entry.file_name() == NODE_MANIFEST)
                    && !is_served(&path)
                {
                    self.note(path)?;
                }
            }
            self.listed.insert(folder);
        }
        Ok(())
    }

    /// Notes the record of `place`, and tells whether something stands there.
    fn note(&mut self, place: PathBuf) -> Result<bool, Uncompared> {
        if self.stats.len() >= COMPARED_MAX {
            return Err(Uncompared::Compared);
        }
        let metadata = std::fs::metadata(&place).ok();
        let exists = metadata.is_some();
        self.stats
            .insert(place, metadata.as_ref().map(FileStat::of));
        Ok(exists)
    }

    /// Whether a place changed less than [`SETTLED_AFTER`] before `now`.
    fn has_changed_since(&self, now: SystemTime) -> bool {
        let stats = self.stats.values().flatten();
        let mut changes = stats.filter_map(|stat| stat.modified);
        changes.any(|change| {
            now.duration_since(change)
                .is_ok_and(|age| age < SETTLED_AFTER)
        })
    }
}

/// The entries of `folder` that can be read.
fn entries(folder: &Path) -> impl Iterator<Item = std::fs::DirEntry> + use<> {
    std::fs::read_dir(folder).into_iter().flatten().flatten()
}

fn is_installed(path: &Path) -> bool {
    path.iter().any(|part| part == NODE_FOLDER)
}

fn is_typescript(path: &Path) -> bool {
    let extension = path.extension().and_then(std::ffi::OsStr::to_str);
    extension.is_some_and(|extension| TYPESCRIPT_EXTENSIONS.contains(&extension))
}

fn project_path(path: &Path) -> Option<ProjectPath> {
    let parts: Option<Vec<_>> = path.iter().map(std::ffi::OsStr::to_str).collect();
    ProjectPath::new(parts?.join("/")).ok()
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;

    use super::*;

    /// The installation of the project in `root`, once every change in it is long over.
    fn settled(root: &Path) -> Installation {
        let later = SystemTime::now() + SETTLED_AFTER * 100;
        let is_served = |path: &Path| path.ends_with("source.ts");
        let environment = root.join("site-packages");
        let places = ([root.to_path_buf()], [environment]);
        Installation::of(places, None, &is_served, later)
    }

    /// Stamps `place` with an early time, so that its next change shows however coarse the
    /// clock of the file system is.
    fn stamp(place: &Path) -> std::io::Result<()> {
        let early = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        fs::File::open(place)?.set_modified(early)
    }

    #[test]
    fn an_installation_differs_once_a_package_is_added_or_removed() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        for added in [
            "site-packages",
            "site-packages/greeting-1.0.0.dist-info",
            "node_modules",
            "node_modules/greeting",
            "node_modules/@types",
            "node_modules/@types/greeting",
            "node_modules/.pnpm",
            "node_modules/.pnpm/greeting@1.0.0",
        ] {
            let added = root.join(added);
            let above = added.parent().unwrap_or(&root);
            stamp(above)?;
            let before = settled(&root);
            assert_eq!(settled(&root), before, "{}", added.display());
            fs::create_dir(&added)?;
            assert_ne!(settled(&root), before, "{}", added.display());
        }
        // A package manager that changes a package below another one writes its list.
        for text in ["{}", "{\"packages\": {}}"] {
            let before = settled(&root);
            fs::write(root.join("node_modules/.package-lock.json"), text)?;
            assert_ne!(settled(&root), before, "{text}");
        }
        stamp(&root.join("node_modules"))?;
        let before = settled(&root);
        fs::remove_dir(root.join("node_modules/greeting"))?;
        assert_ne!(settled(&root), before);
        Ok(())
    }

    /// A linked worktree often has a link to the packages of the main one.
    #[test]
    fn a_link_stands_for_the_folder_it_leads_to() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().canonicalize()?;
        let (project, shared) = (base.join("project"), base.join("shared"));
        fs::create_dir(&project)?;
        fs::create_dir_all(shared.join("@types"))?;
        std::os::unix::fs::symlink(&shared, project.join(NODE_FOLDER))?;
        for added in ["greeting", "@types/greeting"] {
            let added = shared.join(added);
            stamp(added.parent().unwrap_or(&shared))?;
            let before = settled(&project);
            fs::create_dir(&added)?;
            assert_ne!(settled(&project), before, "{}", added.display());
        }
        Ok(())
    }

    /// The build output of a linked package is compared. The index follows the files the
    /// project serves.
    #[test]
    fn an_installation_differs_once_a_linked_package_is_built_again() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let package = root.join("packages/greeting");
        fs::create_dir_all(package.join("dist"))?;
        fs::create_dir_all(root.join("node_modules/@scope"))?;
        let link = root.join("node_modules/@scope/greeting");
        std::os::unix::fs::symlink("../../packages/greeting", link)?;
        fs::write(package.join("source.ts"), "export {};\n")?;
        let first = settled(&root);
        fs::write(package.join("source.ts"), "export const one = 1;\n")?;
        assert_eq!(settled(&root), first);
        for (file, text) in [
            ("dist/index.d.ts", "export {};\n"),
            ("dist/index.d.ts", "export declare const one: number;\n"),
            (NODE_MANIFEST, "{}\n"),
            (NODE_MANIFEST, "{\"types\": \"dist/index.d.ts\"}\n"),
        ] {
            let before = settled(&root);
            fs::write(package.join(file), text)?;
            assert_ne!(settled(&root), before, "{file}: {text}");
        }
        Ok(())
    }

    #[test]
    fn a_change_that_is_not_long_over_is_not_compared() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let modules = directory.path().join(NODE_FOLDER);
        fs::create_dir(&modules)?;
        let changed = fs::metadata(&modules)?.modified()?;
        let read = |now| {
            let places = ([directory.path().to_path_buf()], []);
            Installation::of(places, None, &|_| false, now)
        };
        let recent = read(changed + SETTLED_AFTER / 2);
        assert!(!recent.is_comparable());
        assert_eq!(recent.exceeded(), None);
        assert_eq!(recent.clone(), recent);
        assert_ne!(read(changed + SETTLED_AFTER / 2), recent);
        assert!(read(changed + SETTLED_AFTER).is_comparable());
        Ok(())
    }

    #[test]
    fn an_installation_over_a_bound_is_not_compared() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let read = |count: usize| {
            let folders = (0..count).map(|folder| root.join(folder.to_string()));
            Installation::of((folders, []), None, &|_| false, SystemTime::now())
        };
        assert_eq!(read(COMPARED_MAX).exceeded(), None);
        let (bound, _) = read(COMPARED_MAX + 1).exceeded().unwrap_or_default();
        assert_eq!(bound, COMPARED_MAX);

        let package = root.join("package");
        for folder in 0..LISTED_MAX {
            fs::create_dir_all(package.join(folder.to_string()))?;
        }
        fs::create_dir(root.join(NODE_FOLDER))?;
        std::os::unix::fs::symlink(&package, root.join("node_modules/package"))?;
        let over = settled(&root);
        assert!(!over.is_comparable());
        assert_eq!(over.exceeded().map(|(bound, _)| bound), Some(LISTED_MAX));
        fs::remove_dir(package.join("0"))?;
        assert!(settled(&root).is_comparable());
        Ok(())
    }
}
