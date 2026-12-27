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

use std::collections::BTreeSet;

use rift_core::ProjectPath;
use rift_syntax::RustSymbolKind;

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

fn within(path: &str, directory: &str) -> bool {
    directory.is_empty()
        || path
            .strip_prefix(directory)
            .is_some_and(|rest| rest.starts_with('/'))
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
}

/// The files of a tree, read for its structure.
pub(super) trait TreeFiles {
    /// The parsed source file at `path`.
    fn source(&self, path: &ProjectPath) -> Option<&IndexedFile>;
    /// Every parsed source file's path.
    fn sources(&self) -> Box<dyn Iterator<Item = &ProjectPath> + '_>;
    /// The text of the file at `path`, parsed or not.
    fn text(&self, path: &ProjectPath) -> Option<&str>;
    /// Whether the tree answers for `path` at all.
    fn holds(&self, path: &ProjectPath) -> bool;
}

impl TreeFiles for WorkspaceIndex {
    fn source(&self, path: &ProjectPath) -> Option<&IndexedFile> {
        self.files.get(path).map(AsRef::as_ref)
    }

    fn sources(&self) -> Box<dyn Iterator<Item = &ProjectPath> + '_> {
        Box::new(self.files.keys())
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

    fn sources(&self) -> Box<dyn Iterator<Item = &ProjectPath> + '_> {
        Box::new(self.files.keys())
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
        self.widen_unresolved(
            &self.package_directory(path),
            &BTreeSet::from([module_name(path.as_str())]),
            placed,
        );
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
        self.widen_unresolved(
            &self.package_directory(path),
            &BTreeSet::from([module.to_owned()]),
            placed,
        );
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
        placed.moved.extend(
            self.tree
                .sources()
                .filter(|path| within(path.as_str(), directory))
                .cloned(),
        );
    }

    /// The files of the base below `directory` that state a reference with no target and
    /// name one of `names` in their text.
    fn widen_unresolved(&self, directory: &str, names: &BTreeSet<String>, placed: &mut Widened) {
        if names.is_empty() {
            return;
        }
        let names = names
            .iter()
            .flat_map(|name| [name.clone(), name.replace('-', "_")])
            .collect::<BTreeSet<_>>();
        for path in self.base.semantics.files_with_unresolved_uses() {
            if !within(path, directory) {
                continue;
            }
            let Ok(path) = ProjectPath::new(path) else {
                continue;
            };
            let mentioned = self
                .base
                .text(&path)
                .is_some_and(|text| names.iter().any(|name| text.contains(name.as_str())));
            if mentioned {
                placed.referring.insert(path);
            }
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
}
