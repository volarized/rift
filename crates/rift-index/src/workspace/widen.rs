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

/// Every directory above a path, the nearest one first and the empty root last.
fn directories(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(directory(path)), |below| {
        (!below.is_empty()).then(|| directory(below))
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
    /// The modules that came or went, by the directory of the package each belongs to. A
    /// file below it that states a reference with no target can name one of them.
    named: BTreeMap<String, BTreeSet<String>>,
}

impl Widened {
    /// Records that `module` came or went in the package at `package`. A dash in the name
    /// is an underscore where Rust and Python spell it.
    fn name(&mut self, package: String, module: &str) {
        let names = self.named.entry(package).or_default();
        names.insert(module.replace('-', "_"));
        names.insert(module.to_owned());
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
}

impl<'tree> Structure<'tree> {
    pub(super) const fn new(tree: &'tree dyn TreeFiles, base: &'tree WorkspaceIndex) -> Self {
        Self { tree, base }
    }

    /// The files whose module placement or references the delta may change besides the
    /// changed ones: see the module documentation.
    pub(super) fn placed(&self, changed: &BTreeSet<ProjectPath>) -> Widened {
        let mut placed = self.widened(changed);
        self.widen_unresolved(&mut placed);
        placed
    }

    /// The files whose module placement the delta may change, as [`Self::placed`] finds
    /// them. The files that name a module without a target are not looked for.
    pub(super) fn moved(&self, changed: &BTreeSet<ProjectPath>) -> BTreeSet<ProjectPath> {
        self.widened(changed).moved
    }

    /// What each file of `changed` widens to, and the modules it adds or takes away.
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
        let semantics = &self.base.semantics;
        if in_base {
            for module in semantics.module_subtree(path.as_str()) {
                placed.moved.extend(ProjectPath::new(module).ok());
            }
            for declaring in semantics.declared_by(path.as_str()) {
                if !is_manifest(file_name(declaring)) {
                    placed.referring.extend(ProjectPath::new(declaring).ok());
                }
            }
        }
        if is_rust(path.as_str()) {
            self.widen_below(&module_directory(path.as_str()), placed);
            for parent in self.rust_declaring_candidates(path) {
                placed.referring.insert(parent);
            }
        }
        placed.name(self.package_directory(path), &module_name(path.as_str()));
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
        let semantics = &self.base.semantics;
        for candidate in [file, module_file].into_iter().chain(literal) {
            if let Some(held) = self.tree_or_base(&candidate) {
                for member in semantics.module_subtree(held.as_str()) {
                    placed.moved.extend(ProjectPath::new(member).ok());
                }
                self.widen_below(&module_directory(held.as_str()), placed);
                placed.moved.insert(held);
            }
        }
        self.widen_below(&joined(&nested, module), placed);
        placed.name(self.package_directory(path), module);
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

    /// Every file of the tree below `directory`.
    fn widen_below(&self, directory: &str, placed: &mut Widened) {
        let prefix = joined(directory, "");
        let below = self.tree.sources_below(&prefix);
        placed.moved.extend(below.cloned());
    }

    /// The files of the base that state a reference with no target and name in their text a
    /// module that came or went in a package above them. Each file is read once, whatever
    /// number of files changed: by the threads of the pool this runs on, or by this one.
    fn widen_unresolved(&self, placed: &mut Widened) {
        let modules = std::mem::take(&mut placed.named);
        if modules.is_empty() {
            return;
        }
        let base = self.base;
        let mentioning = |path: &str| {
            let mut names = directories(path)
                .filter_map(|directory| modules.get(directory))
                .flatten()
                .peekable();
            names.peek()?;
            let path = ProjectPath::new(path).ok()?;
            let text = base.text(&path)?;
            names
                .any(|name| text.contains(name.as_str()))
                .then_some(path)
        };
        let unresolved = base.semantics.files_with_unresolved_uses();
        if rayon::current_thread_index().is_some() {
            let unresolved = unresolved.collect::<Vec<_>>();
            let found = unresolved.par_iter().filter_map(|path| mentioning(path));
            placed.referring.extend(found.collect::<Vec<_>>());
        } else {
            placed.referring.extend(unresolved.filter_map(mentioning));
        }
    }

    /// The directory of the package a source file belongs to: the nearest folder holding a
    /// manifest of the tree or of the base, empty for the root.
    fn package_directory(&self, path: &ProjectPath) -> String {
        let mut directory = self::directory(path.as_str());
        loop {
            let manifest = |name: &str| {
                ProjectPath::new(joined(directory, name))
                    .is_ok_and(|manifest| self.tree.holds(&manifest) || self.base.holds(&manifest))
            };
            if [
                "Cargo.toml",
                "package.json",
                "pyproject.toml",
                "pom.xml",
                "build.gradle",
                "build.gradle.kts",
            ]
            .into_iter()
            .any(manifest)
            {
                return directory.to_owned();
            }
            if directory.is_empty() {
                return String::new();
            }
            directory = self::directory(directory);
        }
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
