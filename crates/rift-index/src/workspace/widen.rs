//! The files an overlay places again because its delta changes the tree's structure.
//!
//! A delta that adds, deletes or renames a source file, or adds, removes or renames a module
//! declaration, moves files the delta does not touch. Those files are found by reference: a
//! module's subtree and the files its base states a use of, and the files whose references
//! the base left without a target. An edit to a crate root or a module file that leaves the
//! structure alone widens nothing.
//!
//! A `build.rs` and an `__init__.py` widen nothing, whether they are edited, added or removed.
//! No module path names a build script, and a file beside an `__init__.py` is the module it is
//! without it. What either decides of another file is compared as a manifest's word is, below.
//!
//! A `Cargo.toml`, `package.json`, `tsconfig.json` or `pyproject.toml` widens nothing here,
//! whatever its edit changes. What such a manifest says reaches a file in one of two ways,
//! and each is compared as the value its reader takes. It places the file: a build over the
//! tree compares every placement with the one the base holds. Or it answers a question a
//! static pass asked: the pass runs again when the answer is another one.
//!
//! A Gradle script or a pom widens nothing either. No placement and no pass reads one: a Java
//! or Kotlin file is placed by its own path and resolved from sources. The language versions
//! they state belong to the dependency context, which compares them itself.

use std::collections::{BTreeMap, BTreeSet};

use aho_corasick::AhoCorasick;
use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
use rift_core::ProjectPath;
use rift_syntax::RustSymbolKind;

use super::overlay::paths_below;
use super::{IndexContents, IndexedFile, WorkspaceIndex};

/// A source file that roots or builds a module tree, by language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootKind {
    /// `lib.rs` or `main.rs`: its modules sit beside it.
    RustCrateRoot,
    /// `mod.rs`: its modules sit beside it.
    RustModuleFile,
    /// `build.rs`: a crate of its own.
    RustBuildScript,
    /// `__init__.py`: its folder is a package.
    PythonInit,
}

impl RootKind {
    fn of(name: &str) -> Option<Self> {
        match name {
            "lib.rs" | "main.rs" => Some(Self::RustCrateRoot),
            "mod.rs" => Some(Self::RustModuleFile),
            "build.rs" => Some(Self::RustBuildScript),
            "__init__.py" => Some(Self::PythonInit),
            _ => None,
        }
    }
}

/// Whether a file of this name is a manifest whose words are compared where they are read.
fn is_manifest(name: &str) -> bool {
    matches!(
        name,
        "Cargo.toml" | "package.json" | "tsconfig.json" | "pyproject.toml"
    )
}

/// The directory of a path, empty for a path at the root.
fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn is_rust(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|extension| extension == "rs")
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The directory a Rust or other module file places the modules it declares in: the
/// folder of a crate root or `mod.rs`, a folder named like the file for any other file.
fn module_directory(path: &str) -> String {
    match RootKind::of(file_name(path)) {
        Some(RootKind::RustCrateRoot | RootKind::RustModuleFile) => directory(path).to_owned(),
        _ => path
            .rsplit_once('.')
            .map_or(path, |(stem, _)| stem)
            .to_owned(),
    }
}

/// The name a file's module is referred to by: its stem, or its folder for `mod.rs`.
fn module_name(path: &str) -> String {
    let name = match RootKind::of(file_name(path)) {
        Some(RootKind::RustModuleFile) => file_name(directory(path)),
        _ => file_name(path)
            .rsplit_once('.')
            .map_or(file_name(path), |(stem, _)| stem),
    };
    name.to_owned()
}

/// `relative` taken from `directory`, with its `.` and `..` segments applied.
fn resolved(directory: &str, relative: &str) -> Option<String> {
    let mut segments = directory
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            segment => segments.push(segment),
        }
    }
    Some(segments.join("/"))
}

/// `directory` and every one above it, the empty root last.
fn directories(directory: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(directory), |below| {
        (!below.is_empty()).then(|| self::directory(below))
    })
}

fn joined(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
    }
}

/// The module declarations of a Rust file: each `mod name;` with its container and the
/// `#[path]` text it carries.
fn module_declarations(file: &rift_analysis::IndexedFile) -> BTreeSet<(String, String, String)> {
    file.syntax()
        .symbols()
        .iter()
        .filter(|symbol| RustSymbolKind::Module.matches(symbol.kind) && symbol.body_range.is_none())
        .map(|symbol| {
            let path = match &symbol.module_path {
                Some(rift_syntax::RustModulePath::Literal { path, .. }) => path.as_str().to_owned(),
                Some(rift_syntax::RustModulePath::Conditional { attributes }) => attributes
                    .iter()
                    .filter_map(|range| {
                        file.source().get(
                            usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?,
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                Some(rift_syntax::RustModulePath::Absent) => String::new(),
                Some(rift_syntax::RustModulePath::Unknown) | None => "?".to_owned(),
            };
            (
                symbol.container.clone().unwrap_or_default(),
                symbol.name.clone(),
                path,
            )
        })
        .collect()
}

/// The files a structure change widens to.
#[derive(Debug, Default)]
pub(super) struct Widened {
    /// Files whose module placement changes: the files that read them are placed again too.
    pub(super) moved: BTreeSet<ProjectPath>,
    /// Files that declare or name a moved module, or a dependency, and are resolved again
    /// alone.
    pub(super) referring: BTreeSet<ProjectPath>,
    /// Changed crate roots, module files and manifests: files read by every file they
    /// place, which name only the files that use their declarations.
    pub(super) roots: BTreeSet<ProjectPath>,
    /// What the changed files ask for, until it is looked for.
    sought: Sought,
}

/// What the changed files ask of the tree and of its base. It is collected over all of them
/// and looked for once, so that a delta of many files searches no more often than one of a
/// single file.
#[derive(Debug, Default)]
struct Sought {
    /// The files whose modules move with every module below them in the base.
    modules: BTreeSet<ProjectPath>,
    /// The start of the path of every file below a folder whose modules move.
    folders: BTreeSet<String>,
    /// The files of the base this tree does not hold: what declared them is resolved again.
    removed: BTreeSet<ProjectPath>,
    /// The modules that came or went, by the directory of the file that is or declares each.
    named: BTreeMap<String, BTreeSet<String>>,
}

impl Sought {
    /// Records that `module` came or went at a file of `directory`. A dash in the name is an
    /// underscore where Rust and Python spell it.
    fn name(&mut self, directory: &str, module: &str) {
        let names = self.named.entry(directory.to_owned()).or_default();
        names.insert(module.replace('-', "_"));
        names.insert(module.to_owned());
    }
}

/// The names of the modules that came or went in one package, as one search: a text is read
/// once for all of them.
struct ModuleNames(Option<AhoCorasick>);

impl ModuleNames {
    fn new(names: &BTreeSet<String>) -> Self {
        Self(AhoCorasick::new(names).ok())
    }

    /// Whether `text` contains one of the names, at any place and as a part of a longer word
    /// too. Names that are too many for one search can be in any text.
    fn occur_in(&self, text: &str) -> bool {
        self.0.as_ref().is_none_or(|names| names.is_match(text))
    }
}

/// What a search over a delta did, counted for the tests.
#[cfg(test)]
struct Visits {
    /// Texts read for the names of one package.
    texts: std::sync::atomic::AtomicUsize,
    /// Folders asked for a manifest.
    folders: std::sync::atomic::AtomicUsize,
    /// Passes over the module declarations of the base.
    declarations: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl Visits {
    const fn new() -> Self {
        Self {
            texts: std::sync::atomic::AtomicUsize::new(0),
            folders: std::sync::atomic::AtomicUsize::new(0),
            declarations: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn count(counter: &std::sync::atomic::AtomicUsize) {
        counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The files of a tree, read for its structure.
pub(super) trait TreeFiles {
    /// The parsed source file at `path`.
    fn source(&self, path: &ProjectPath) -> Option<&IndexedFile>;
    /// The path of every parsed source file that starts with `prefix`.
    fn sources_below<'tree>(
        &'tree self,
        prefix: &'tree str,
    ) -> Box<dyn Iterator<Item = &'tree ProjectPath> + 'tree>;
    /// The text of the file at `path`, parsed or not.
    fn text(&self, path: &ProjectPath) -> Option<&str>;
    /// Whether the tree answers for `path` at all.
    fn holds(&self, path: &ProjectPath) -> bool;
}

impl TreeFiles for WorkspaceIndex {
    fn source(&self, path: &ProjectPath) -> Option<&IndexedFile> {
        self.files.get(path).map(AsRef::as_ref)
    }

    fn sources_below<'tree>(
        &'tree self,
        prefix: &'tree str,
    ) -> Box<dyn Iterator<Item = &'tree ProjectPath> + 'tree> {
        self.files.keys_below(prefix)
    }

    fn text(&self, path: &ProjectPath) -> Option<&str> {
        self.source(path)
            .map(rift_analysis::IndexedFile::source)
            .or_else(|| self.text_files.get(path).map(|file| file.content()))
    }

    fn holds(&self, path: &ProjectPath) -> bool {
        self.holds_path(path)
    }
}

impl TreeFiles for IndexContents {
    fn source(&self, path: &ProjectPath) -> Option<&IndexedFile> {
        self.files.get(path).map(AsRef::as_ref)
    }

    fn sources_below<'tree>(
        &'tree self,
        prefix: &'tree str,
    ) -> Box<dyn Iterator<Item = &'tree ProjectPath> + 'tree> {
        Box::new(paths_below(&self.files, prefix))
    }

    fn text(&self, path: &ProjectPath) -> Option<&str> {
        self.source(path)
            .map(rift_analysis::IndexedFile::source)
            .or_else(|| self.text_files.get(path).map(|file| file.content()))
    }

    fn holds(&self, path: &ProjectPath) -> bool {
        self.files.contains_key(path)
            || self.text_files.contains_key(path)
            || self.framework_sources.contains_key(path)
            || self.left_out.contains_key(path)
    }
}

/// The tree a delta lays over a base, read for the structure it changes.
pub(super) struct Structure<'tree> {
    tree: &'tree dyn TreeFiles,
    base: &'tree WorkspaceIndex,
    #[cfg(test)]
    visits: Visits,
}

impl<'tree> Structure<'tree> {
    pub(super) const fn new(tree: &'tree dyn TreeFiles, base: &'tree WorkspaceIndex) -> Self {
        Self {
            tree,
            base,
            #[cfg(test)]
            visits: Visits::new(),
        }
    }

    /// The files whose module placement or references the delta may change besides the
    /// changed ones: see the module documentation.
    pub(super) fn placed(&self, changed: &BTreeSet<ProjectPath>) -> Widened {
        let mut placed = self.widened(changed);
        let sought = std::mem::take(&mut placed.sought);
        self.widen_moved(&sought, &mut placed.moved);
        self.widen_declaring(&sought.removed, &mut placed.referring);
        self.widen_unresolved(&sought.named, &mut placed.referring);
        placed
    }

    /// The files whose module placement the delta may change, as [`Self::placed`] finds
    /// them. The files that declare or name such a module are not looked for.
    pub(super) fn moved(&self, changed: &BTreeSet<ProjectPath>) -> BTreeSet<ProjectPath> {
        let mut placed = self.widened(changed);
        self.widen_moved(&placed.sought, &mut placed.moved);
        placed.moved
    }

    /// What each file of `changed` widens to by itself, and what it asks to look for.
    fn widened(&self, changed: &BTreeSet<ProjectPath>) -> Widened {
        let mut placed = Widened::default();
        for path in changed {
            let name = file_name(path.as_str());
            if is_manifest(name)
                || matches!(
                    RootKind::of(name),
                    Some(RootKind::RustCrateRoot | RootKind::RustModuleFile | RootKind::PythonInit)
                )
            {
                placed.roots.insert(path.clone());
            }
            self.widen_for(path, &mut placed);
        }
        placed
    }

    fn widen_for(&self, path: &ProjectPath, placed: &mut Widened) {
        let name = file_name(path.as_str());
        if is_manifest(name)
            || matches!(
                RootKind::of(name),
                Some(RootKind::RustBuildScript | RootKind::PythonInit)
            )
        {
            return;
        }
        let before = self.base.source(path);
        let after = self.tree.source(path);
        match (before, after) {
            (None, None) => {}
            (Some(_), None) | (None, Some(_)) => {
                self.widen_module(path, before.is_some(), placed);
            }
            (Some(before), Some(after)) => {
                if is_rust(path.as_str()) {
                    let (before, after) = (module_declarations(before), module_declarations(after));
                    for (container, module, literal) in before.symmetric_difference(&after) {
                        self.widen_declared(path, (container, module, literal), placed);
                    }
                }
            }
        }
    }

    /// An added, deleted or renamed source file: the files below the module it is, the
    /// files that declare it, and the files whose references named nothing.
    fn widen_module(&self, path: &ProjectPath, in_base: bool, placed: &mut Widened) {
        if in_base {
            placed.sought.modules.insert(path.clone());
            placed.sought.removed.insert(path.clone());
        }
        if is_rust(path.as_str()) {
            let below = module_directory(path.as_str());
            placed.sought.folders.insert(joined(&below, ""));
            for parent in self.rust_declaring_candidates(path) {
                placed.referring.insert(parent);
            }
        }
        let name = module_name(path.as_str());
        placed.sought.name(directory(path.as_str()), &name);
    }

    /// The module a `mod` line adds, removes or renames in `path`, as its container, its name
    /// and the `#[path]` text of the declaration that differs: the module's file, where
    /// the declaration places it, and the files below it, and the files that named nothing
    /// there. A `#[path]` that changes names the old and the new file alike.
    fn widen_declared(
        &self,
        path: &ProjectPath,
        (container, module, literal): (&str, &str, &str),
        placed: &mut Widened,
    ) {
        let own = module_directory(path.as_str());
        let nested = container
            .split("::")
            .filter(|segment| !segment.is_empty())
            .fold(own, |directory, segment| joined(&directory, segment));
        let file = joined(&nested, &format!("{module}.rs"));
        let module_file = joined(&joined(&nested, module), "mod.rs");
        let from = if container.is_empty() {
            directory(path.as_str()).to_owned()
        } else {
            nested.clone()
        };
        let literal = (!literal.is_empty() && is_rust(literal))
            .then(|| resolved(&from, literal))
            .flatten();
        let sought = &mut placed.sought;
        for candidate in [file, module_file].into_iter().chain(literal) {
            if let Some(held) = self.tree_or_base(&candidate) {
                let below = module_directory(held.as_str());
                sought.folders.insert(joined(&below, ""));
                sought.modules.insert(held);
            }
        }
        sought.folders.insert(joined(&joined(&nested, module), ""));
        sought.name(directory(path.as_str()), module);
    }

    /// The path as a file of the tree or of the base.
    fn tree_or_base(&self, path: &str) -> Option<ProjectPath> {
        let path = ProjectPath::new(path).ok()?;
        (self.tree.source(&path).is_some() || self.base.source(&path).is_some()).then_some(path)
    }

    /// The files that could declare the Rust module file `path`.
    fn rust_declaring_candidates(&self, path: &ProjectPath) -> Vec<ProjectPath> {
        let directory = directory(path.as_str());
        let parent_directory = self::directory(directory);
        let parent_name = file_name(directory);
        [
            joined(directory, "mod.rs"),
            joined(directory, "lib.rs"),
            joined(directory, "main.rs"),
            joined(parent_directory, &format!("{parent_name}.rs")),
            joined(&joined(parent_directory, parent_name), "mod.rs"),
        ]
        .into_iter()
        .filter_map(|candidate| self.tree_or_base(&candidate))
        .collect()
    }

    /// The files of `sought` whose modules move, every module file below them in the base, and
    /// every file of the tree below the folders.
    fn widen_moved(&self, sought: &Sought, moved: &mut BTreeSet<ProjectPath>) {
        let modules = sought.modules.iter().map(ProjectPath::as_str);
        for module in self.base.semantics.module_subtrees(modules) {
            moved.extend(ProjectPath::new(module).ok());
        }
        let mut walked = None::<&str>;
        for prefix in &sought.folders {
            // The folders below another one come right after it, and were walked with it.
            if walked.is_some_and(|walked| prefix.starts_with(walked)) {
                continue;
            }
            walked = Some(prefix.as_str());
            moved.extend(self.tree.sources_below(prefix).cloned());
        }
    }

    /// The source files of the base that declare one of the `removed` ones as a module.
    fn widen_declaring(
        &self,
        removed: &BTreeSet<ProjectPath>,
        referring: &mut BTreeSet<ProjectPath>,
    ) {
        if removed.is_empty() {
            return;
        }
        #[cfg(test)]
        Visits::count(&self.visits.declarations);
        let removed = removed.iter().map(ProjectPath::as_str).collect();
        for declaring in self.base.semantics.declared_by(&removed) {
            if !is_manifest(file_name(declaring)) {
                referring.extend(ProjectPath::new(declaring).ok());
            }
        }
    }

    /// The files of the base that state a reference with no target and name in their text a
    /// module that came or went in a package above them. Each file is read once for each of
    /// these packages, whatever number of files changed: by the threads of the pool this runs
    /// on, or by this one.
    fn widen_unresolved(
        &self,
        named: &BTreeMap<String, BTreeSet<String>>,
        referring: &mut BTreeSet<ProjectPath>,
    ) {
        if named.is_empty() {
            return;
        }
        let modules = self.names_by_package(named);
        let base = self.base;
        #[cfg(test)]
        let texts = &self.visits.texts;
        let mentioning = |path: &str| {
            let mut packages = directories(directory(path))
                .filter_map(|directory| modules.get(directory))
                .peekable();
            packages.peek()?;
            let path = ProjectPath::new(path).ok()?;
            let text = base.text(&path)?;
            packages
                .any(|names| {
                    #[cfg(test)]
                    Visits::count(texts);
                    names.occur_in(text)
                })
                .then_some(path)
        };
        let unresolved = base.semantics.files_with_unresolved_uses();
        if rayon::current_thread_index().is_some() {
            let unresolved = unresolved.collect::<Vec<_>>();
            let found = unresolved.par_iter().filter_map(|path| mentioning(path));
            referring.extend(found.collect::<Vec<_>>());
        } else {
            referring.extend(unresolved.filter_map(mentioning));
        }
    }

    /// The modules `named` holds by the directory of a file, by the directory of the package
    /// that file belongs to.
    fn names_by_package(
        &self,
        named: &BTreeMap<String, BTreeSet<String>>,
    ) -> BTreeMap<String, ModuleNames> {
        let mut packages = BTreeMap::new();
        let mut modules = BTreeMap::<&str, BTreeSet<String>>::new();
        for (directory, names) in named {
            let package = self.package_directory(directory, &mut packages);
            let held = modules.entry(package).or_default();
            held.extend(names.iter().cloned());
        }
        modules
            .into_iter()
            .map(|(package, names)| (package.to_owned(), ModuleNames::new(&names)))
            .collect()
    }

    /// The directory of the package the source files of `directory` belong to: the nearest
    /// folder holding a manifest of the tree or of the base, empty for the root. `packages`
    /// keeps the answer of every folder asked on the way.
    fn package_directory<'path>(
        &self,
        directory: &'path str,
        packages: &mut BTreeMap<&'path str, &'path str>,
    ) -> &'path str {
        let mut package = "";
        let mut asked = Vec::new();
        for folder in directories(directory) {
            if let Some(held) = packages.get(folder) {
                package = *held;
                break;
            }
            asked.push(folder);
            if self.holds_manifest(folder) {
                package = folder;
                break;
            }
        }
        packages.extend(asked.into_iter().map(|folder| (folder, package)));
        package
    }

    /// Whether the tree or the base holds a package manifest in `directory` itself.
    fn holds_manifest(&self, directory: &str) -> bool {
        #[cfg(test)]
        Visits::count(&self.visits.folders);
        [
            "Cargo.toml",
            "package.json",
            "pyproject.toml",
            "pom.xml",
            "build.gradle",
            "build.gradle.kts",
        ]
        .into_iter()
        .any(|name| {
            ProjectPath::new(joined(directory, name))
                .is_ok_and(|manifest| self.tree.holds(&manifest) || self.base.holds(&manifest))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_resolves_from_the_declaring_directory() {
        assert_eq!(
            resolved("src", "impl/old.rs").as_deref(),
            Some("src/impl/old.rs")
        );
        assert_eq!(resolved("src/a", "../x.rs").as_deref(), Some("src/x.rs"));
        assert_eq!(resolved("", "../x.rs"), None);
    }

    /// Three packages, one of them inside another. A file calls what no file declares yet.
    const BASE: &[(&str, &str)] = &[
        (
            "alpha/Cargo.toml",
            "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n",
        ),
        (
            "alpha/src/lib.rs",
            "pub mod dashed;\npub mod gone;\npub mod plain;\npub mod user;\n",
        ),
        ("alpha/src/gone.rs", "pub fn value() {}\n"),
        (
            "alpha/src/user.rs",
            "pub fn user() {\n    crate::late::value();\n}\n",
        ),
        (
            "alpha/src/plain.rs",
            "pub fn plain() {\n    gone_by();\n    crate::early::value();\n}\n",
        ),
        (
            "alpha/src/dashed.rs",
            "pub fn dashed() {\n    crate::two_words::value();\n}\n",
        ),
        ("alpha/src/deep/inner.rs", "pub fn held() {}\n"),
        ("alpha/src/deeper.rs", "pub fn beside() {}\n"),
        (
            "alpha/nested/Cargo.toml",
            "[package]\nname = \"nested\"\nversion = \"0.1.0\"\n",
        ),
        (
            "alpha/nested/src/lib.rs",
            "pub fn nested() {\n    crate::late::value();\n    crate::early::value();\n}\n",
        ),
        (
            "beta/Cargo.toml",
            "[package]\nname = \"beta\"\nversion = \"0.1.0\"\n",
        ),
        (
            "beta/src/lib.rs",
            "pub fn beta() {\n    crate::late::value();\n    crate::early::value();\n}\n",
        ),
    ];

    /// What the tree holds beside the files of [`BASE`], or in place of one.
    const DELTA: &[(&str, &str)] = &[
        (
            "alpha/src/lib.rs",
            "pub mod dashed;\npub mod deep;\npub mod late;\npub mod plain;\npub mod user;\n",
        ),
        ("alpha/src/deep.rs", "pub mod inner;\n"),
        ("alpha/src/late.rs", "pub fn value() {}\n"),
        (
            "alpha/web/two-words.ts",
            "export function value(): void {}\n",
        ),
        ("alpha/nested/src/early.rs", "pub fn value() {}\n"),
    ];

    const REMOVED: &str = "alpha/src/gone.rs";

    /// The files of `files` indexed as one whole tree.
    fn indexed<'a>(files: impl Iterator<Item = &'a (&'a str, &'a str)>) -> WorkspaceIndex {
        let root = tempfile::tempdir().expect("root");
        for (name, source) in files {
            let file = root.path().join(name);
            std::fs::create_dir_all(file.parent().expect("parent")).expect("directory");
            std::fs::write(file, source).expect("file");
        }
        WorkspaceIndex::build(
            root.path(),
            crate::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("the tree must index")
    }

    fn paths(names: &[&str]) -> BTreeSet<ProjectPath> {
        names
            .iter()
            .map(|name| ProjectPath::new(*name).expect("project path"))
            .collect()
    }

    /// A delta widens to what its files widen to one by one, on a pool and off it.
    #[test]
    fn a_delta_widens_to_what_each_of_its_files_does() {
        let base = indexed(BASE.iter());
        let kept = BASE
            .iter()
            .filter(|(name, _)| *name != REMOVED && !DELTA.iter().any(|(added, _)| added == name));
        let tree = indexed(kept.chain(DELTA));
        let calling = base.semantics.files_with_unresolved_uses();
        let calling = calling.collect::<BTreeSet<_>>();
        for path in [
            "alpha/nested/src/lib.rs",
            "alpha/src/dashed.rs",
            "alpha/src/plain.rs",
            "alpha/src/user.rs",
            "beta/src/lib.rs",
        ] {
            assert!(calling.contains(path), "{path} calls what no file declares");
        }
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build();
        let pool = pool.expect("pool");

        let (lib, nested) = ("alpha/src/lib.rs", "alpha/nested/src/lib.rs");
        let (inner, late) = ("alpha/src/deep/inner.rs", "alpha/src/late.rs");
        let (user, plain, dashed) = (
            "alpha/src/user.rs",
            "alpha/src/plain.rs",
            "alpha/src/dashed.rs",
        );
        let (deep, early) = ("alpha/src/deep.rs", "alpha/nested/src/early.rs");
        let words = "alpha/web/two-words.ts";
        // The changed files, the ones they move and the ones that refer to them.
        let cases: &[(&[&str], &[&str], &[&str])] = &[
            (&[], &[], &[]),
            (&[REMOVED], &[REMOVED], &[lib, plain]),
            (&[deep], &[inner], &[lib]),
            (&[late], &[], &[lib, nested, user]),
            (&[early], &[], &[nested]),
            (&[words], &[], &[dashed]),
            (
                &[REMOVED, deep, late, early, words],
                &[REMOVED, inner],
                &[dashed, lib, nested, plain, user],
            ),
            (
                &[lib, REMOVED, deep, late],
                &[REMOVED, deep, inner, late],
                &[lib, nested, plain, user],
            ),
        ];
        for (changed, moved, referring) in cases {
            let changed = paths(changed);
            let mut apart = Widened::default();
            for path in &changed {
                let alone = BTreeSet::from([path.clone()]);
                let alone = Structure::new(&tree, &base).placed(&alone);
                apart.moved.extend(alone.moved);
                apart.referring.extend(alone.referring);
                apart.roots.extend(alone.roots);
            }
            let together = || Structure::new(&tree, &base).placed(&changed);
            for placed in [together(), pool.install(together)] {
                assert_eq!(placed.moved, paths(moved), "{changed:?}");
                assert_eq!(placed.referring, paths(referring), "{changed:?}");
                assert_eq!(placed.moved, apart.moved, "{changed:?}");
                assert_eq!(placed.referring, apart.referring, "{changed:?}");
                assert_eq!(placed.roots, apart.roots, "{changed:?}");
            }
            let alone = Structure::new(&tree, &base).moved(&changed);
            assert_eq!(alone, apart.moved, "{changed:?}");
        }
    }

    /// One search finds what a search for each name does, where a name is a part of another
    /// one or of a word as well.
    #[test]
    fn one_search_for_many_names_finds_what_one_for_each_does() {
        let names = [
            "gone",
            "gone_by",
            "one",
            "two-words",
            "two_words",
            "a.test",
            "ß",
        ];
        let texts = [
            "",
            "gon",
            "gone",
            "gone_by",
            "gone_b",
            "bone",
            "xtwo_wordsx",
            "two words",
            "a.test.ts",
            "a_test",
            "straße",
        ];
        for count in 0..=names.len() {
            let sought = names.iter().take(count).map(|name| (*name).to_owned());
            let sought = sought.collect::<BTreeSet<_>>();
            let together = ModuleNames::new(&sought);
            for text in texts {
                let apart = sought.iter().any(|name| text.contains(name.as_str()));
                assert_eq!(together.occur_in(text), apart, "{text:?} for {sought:?}");
            }
        }
    }

    /// Removing many files reads the base as often as removing one does.
    #[test]
    fn many_removed_files_are_looked_for_in_one_pass() {
        const PARTS: usize = 48;
        const CALLERS: usize = 4;
        let part = |number: usize| format!("alpha/src/part_{number}.rs");
        let mut library = Vec::new();
        let mut files = vec![(
            "alpha/Cargo.toml".to_owned(),
            "[package]\nname = \"alpha\"\nversion = \"0.1.0\"\n".to_owned(),
        )];
        for number in 0..PARTS {
            library.push(format!("pub mod part_{number};\n"));
            files.push((part(number), "pub fn value() {}\n".to_owned()));
        }
        for number in 0..CALLERS {
            library.push(format!("pub mod caller_{number};\n"));
            files.push((
                format!("alpha/src/caller_{number}.rs"),
                "pub fn call() {\n    crate::absent::value();\n}\n".to_owned(),
            ));
        }
        files.push(("alpha/src/lib.rs".to_owned(), library.concat()));
        let without = |removed: usize| {
            let gone = (0..removed).map(part).collect::<BTreeSet<_>>();
            let kept = files.iter().filter(|(name, _)| !gone.contains(name));
            let kept = kept.map(|(name, source)| (name.as_str(), source.as_str()));
            let kept = kept.collect::<Vec<_>>();
            indexed(kept.iter())
        };
        let base = without(0);
        let unresolved = base.semantics.files_with_unresolved_uses().count();
        assert!(unresolved >= CALLERS, "no file declares what they name");
        for removed in [1, PARTS] {
            let tree = without(removed);
            let gone = (0..removed).map(part).collect::<Vec<_>>();
            let gone = gone.iter().map(String::as_str).collect::<Vec<_>>();
            let gone = paths(&gone);
            let structure = Structure::new(&tree, &base);
            let placed = structure.placed(&gone);
            assert_eq!(placed.moved, gone);
            assert_eq!(placed.referring, paths(&["alpha/src/lib.rs"]));
            let Visits {
                texts,
                folders,
                declarations,
            } = structure.visits;
            assert_eq!(texts.into_inner(), unresolved, "{removed} removed");
            assert_eq!(folders.into_inner(), 2, "{removed} removed");
            assert_eq!(declarations.into_inner(), 1, "{removed} removed");
        }
    }

    /// The files below a folder are those of both layers of an overlay, less the ones it
    /// shadows, and none of a folder whose name only starts the same.
    #[test]
    fn the_files_below_a_folder_are_those_the_overlay_answers_for() {
        let base = indexed(BASE.iter());
        let delta = indexed([("alpha/src/deep/new.rs", "pub fn new() {}\n")].iter());
        let base = crate::WorkspaceBase::new(None, std::sync::Arc::new(base));
        let overlay = delta.over(base, paths(&[REMOVED]));
        for (prefix, expected) in [
            ("", overlay.files.keys().cloned().collect()),
            (
                "alpha/src/deep/",
                paths(&["alpha/src/deep/inner.rs", "alpha/src/deep/new.rs"]),
            ),
            ("alpha/src/gone.rs", BTreeSet::new()),
            ("gamma/", BTreeSet::new()),
        ] {
            let below = overlay.sources_below(prefix).cloned();
            let below = below.collect::<BTreeSet<_>>();
            assert_eq!(below, expected, "{prefix}");
        }
    }
}
