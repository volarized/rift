//! The files an overlay places again because its delta changes the tree's structure.
//!
//! A delta that adds, deletes or renames a source file, adds, removes or renames a module
//! declaration, or changes what a package depends on, targets or builds moves files the
//! delta does not touch. Those files are found by reference: a module's subtree and the
//! files its base states a use of, a dependency's importers, and the files whose
//! references the base left without a target. Only a change of a package's targets,
//! features or build script widens the whole package.
//!
//! An edit to a crate root, a module file or a manifest that leaves the structure alone
//! widens nothing: a manifest is compared as parsed data, so a version or a metadata
//! edit never triggers.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_syntax::{PythonExtension, RustSymbolKind};
use serde_json::Value;

use super::{IndexContents, IndexedFile, WorkspaceIndex};

/// A manifest a package's structure is read from, by language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ManifestKind {
    Cargo,
    PackageJson,
    TsConfig,
    Pyproject,
    Gradle,
    Pom,
}

impl ManifestKind {
    fn of(name: &str) -> Option<Self> {
        match name {
            "Cargo.toml" => Some(Self::Cargo),
            "package.json" => Some(Self::PackageJson),
            "tsconfig.json" => Some(Self::TsConfig),
            "pyproject.toml" => Some(Self::Pyproject),
            "build.gradle" | "build.gradle.kts" => Some(Self::Gradle),
            "pom.xml" => Some(Self::Pom),
            _ => None,
        }
    }
}

/// A source file that roots or builds a module tree, by language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootKind {
    /// `lib.rs` or `main.rs`: its modules sit beside it.
    RustCrateRoot,
    /// `mod.rs`: its modules sit beside it.
    RustModuleFile,
    /// `build.rs`: it builds the whole package.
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

/// What a manifest edit changes in its package.
#[derive(Debug, PartialEq, Eq)]
enum ManifestChange {
    /// Nothing the structure reads: a version or a metadata edit.
    Unchanged,
    /// The dependencies named changed, by the name they are imported under and the
    /// package they stand for. `added` holds the names a file of the tree may now import
    /// that the base could not resolve.
    Dependencies {
        names: BTreeSet<String>,
        added: BTreeSet<String>,
    },
    /// Targets, features, build or anything else the package is read by.
    Package,
}

/// The keys of a manifest no resolution reads.
struct Layout {
    /// Dependency tables of a package, each an import name to its specification.
    named: &'static [&'static [&'static str]],
    /// Dependency tables no package imports from until it names an entry.
    shared: &'static [&'static [&'static str]],
    /// Dependency arrays of requirement strings.
    requirements: &'static [&'static [&'static str]],
    /// Tables of dependency arrays.
    groups: &'static [&'static [&'static str]],
    /// Keys that describe the package and never place a file.
    metadata: &'static [&'static [&'static str]],
}

const CARGO: Layout = Layout {
    named: &[
        &["dependencies"],
        &["dev-dependencies"],
        &["build-dependencies"],
    ],
    shared: &[&["workspace", "dependencies"]],
    requirements: &[],
    groups: &[],
    metadata: &[
        &["package", "version"],
        &["package", "description"],
        &["package", "authors"],
        &["package", "license"],
        &["package", "license-file"],
        &["package", "repository"],
        &["package", "homepage"],
        &["package", "documentation"],
        &["package", "readme"],
        &["package", "keywords"],
        &["package", "categories"],
        &["package", "publish"],
        &["package", "exclude"],
        &["package", "include"],
        &["package", "metadata"],
        &["package", "rust-version"],
        &["workspace", "package", "version"],
        &["workspace", "package", "description"],
        &["workspace", "package", "authors"],
        &["workspace", "package", "license"],
        &["workspace", "package", "repository"],
        &["workspace", "package", "homepage"],
        &["workspace", "package", "documentation"],
        &["workspace", "package", "readme"],
        &["workspace", "package", "keywords"],
        &["workspace", "package", "categories"],
        &["workspace", "package", "publish"],
        &["workspace", "package", "exclude"],
        &["workspace", "package", "include"],
        &["workspace", "package", "rust-version"],
        &["workspace", "metadata"],
        &["workspace", "lints"],
        &["profile"],
        &["lints"],
        &["badges"],
    ],
};

const PACKAGE_JSON: Layout = Layout {
    named: &[
        &["dependencies"],
        &["devDependencies"],
        &["peerDependencies"],
        &["optionalDependencies"],
    ],
    shared: &[],
    requirements: &[],
    groups: &[],
    metadata: &[
        &["version"],
        &["description"],
        &["author"],
        &["contributors"],
        &["license"],
        &["repository"],
        &["homepage"],
        &["bugs"],
        &["keywords"],
        &["scripts"],
        &["files"],
        &["publishConfig"],
    ],
};

const PYPROJECT: Layout = Layout {
    named: &[
        &["tool", "poetry", "dependencies"],
        &["tool", "poetry", "dev-dependencies"],
    ],
    shared: &[],
    requirements: &[&["project", "dependencies"]],
    groups: &[
        &["project", "optional-dependencies"],
        &["dependency-groups"],
    ],
    metadata: &[
        &["project", "version"],
        &["project", "description"],
        &["project", "authors"],
        &["project", "maintainers"],
        &["project", "license"],
        &["project", "readme"],
        &["project", "keywords"],
        &["project", "classifiers"],
        &["project", "urls"],
        &["tool", "poetry", "version"],
        &["tool", "poetry", "description"],
        &["tool", "poetry", "authors"],
        &["tool", "poetry", "maintainers"],
        &["tool", "poetry", "license"],
        &["tool", "poetry", "readme"],
        &["tool", "poetry", "keywords"],
        &["tool", "poetry", "classifiers"],
        &["tool", "poetry", "urls"],
    ],
};

impl ManifestKind {
    /// What changed between the manifest's text before and after the delta.
    fn change(self, before: Option<&str>, after: Option<&str>) -> ManifestChange {
        let (Some(before), Some(after)) = (before, after) else {
            return ManifestChange::Package;
        };
        match self {
            Self::Cargo => Self::parsed(toml_value(before), toml_value(after), Some(&CARGO)),
            Self::Pyproject => {
                Self::parsed(toml_value(before), toml_value(after), Some(&PYPROJECT))
            }
            Self::PackageJson => Self::parsed(
                serde_json::from_str(before).ok(),
                serde_json::from_str(after).ok(),
                Some(&PACKAGE_JSON),
            ),
            Self::TsConfig => Self::parsed(lenient_value(before), lenient_value(after), None),
            Self::Gradle => build_script_change(&gradle_split(before), &gradle_split(after)),
            Self::Pom => build_script_change(&pom_split(before), &pom_split(after)),
        }
    }

    fn parsed(
        before: Option<Value>,
        after: Option<Value>,
        layout: Option<&Layout>,
    ) -> ManifestChange {
        let (Some(mut before), Some(mut after)) = (before, after) else {
            return ManifestChange::Package;
        };
        let Some(layout) = layout else {
            return if before == after {
                ManifestChange::Unchanged
            } else {
                ManifestChange::Package
            };
        };
        let before_dependencies = split(&mut before, layout);
        let after_dependencies = split(&mut after, layout);
        if before != after {
            return ManifestChange::Package;
        }
        let (mut names, added) =
            compared(&before_dependencies.declared, &after_dependencies.declared);
        names.extend(compared(&before_dependencies.shared, &after_dependencies.shared).0);
        if names.is_empty() {
            return ManifestChange::Unchanged;
        }
        ManifestChange::Dependencies { names, added }
    }
}

/// The dependencies of a manifest, each by the name a file imports it under.
type Declared = BTreeMap<String, Value>;

/// The dependencies a manifest declares.
#[derive(Default)]
struct Dependencies {
    /// The package's own tables.
    declared: Declared,
    /// The tables a package inherits an entry from.
    shared: Declared,
}

/// The names of the dependencies that differ between two declarations, and of those among
/// them the tree declares: an alias renamed, or a package replaced, changes both names.
fn compared(before: &Declared, after: &Declared) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut names, mut added) = (BTreeSet::new(), BTreeSet::new());
    for alias in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
        let (was, is) = (before.get(alias), after.get(alias));
        if was == is {
            continue;
        }
        names.insert(alias.clone());
        for specification in [was, is].into_iter().flatten() {
            names.insert(package_of(alias, specification));
        }
        if let Some(specification) = is {
            added.insert(alias.clone());
            added.insert(package_of(alias, specification));
        }
    }
    (names, added)
}

/// The package a dependency is declared for: its `package` key when it renames one.
fn package_of(alias: &str, specification: &Value) -> String {
    specification
        .get("package")
        .and_then(Value::as_str)
        .unwrap_or(alias)
        .to_owned()
}

/// A build script or a pom read as the text that sets the package apart from its
/// dependencies, and the dependencies.
struct Scripted {
    rest: String,
    dependencies: Declared,
}

fn build_script_change(before: &Scripted, after: &Scripted) -> ManifestChange {
    if before.rest != after.rest {
        return ManifestChange::Package;
    }
    let (names, added) = compared(&before.dependencies, &after.dependencies);
    if names.is_empty() {
        return ManifestChange::Unchanged;
    }
    let parts = |names: BTreeSet<String>| {
        names
            .into_iter()
            .flat_map(|name| {
                let mut parts = name.split(':').map(str::to_owned).collect::<Vec<_>>();
                parts.push(name);
                parts
            })
            .collect::<BTreeSet<_>>()
    };
    ManifestChange::Dependencies {
        names: parts(names),
        added: parts(added),
    }
}

/// A Gradle script without its comments, its `version`, `group` and `description`
/// lines, and its dependency lines, which are the dependencies by `group:artifact`.
fn gradle_split(text: &str) -> Scripted {
    let mut rest = Vec::new();
    let mut dependencies = Declared::new();
    for line in uncommented(text).lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        let token = line
            .split(|character: char| character.is_whitespace() || character == '(')
            .next()
            .unwrap_or_default();
        if line.is_empty() {
            continue;
        }
        if matches!(token, "version" | "group" | "description") {
            continue;
        }
        let configuration = token.to_ascii_lowercase();
        if [
            "implementation",
            "api",
            "compileonly",
            "runtimeonly",
            "compile",
            "runtime",
            "annotationprocessor",
            "kapt",
            "ksp",
        ]
        .iter()
        .any(|suffix| configuration.ends_with(suffix))
        {
            let argument = line[token.len()..].trim_start_matches(['(', ' ']);
            let (key, tail) = match argument.chars().next() {
                Some(quote @ ('\'' | '"')) => {
                    let inner = &argument[1..];
                    let end = inner.find(quote).unwrap_or(inner.len());
                    let coordinate = inner[..end]
                        .split(':')
                        .take(2)
                        .collect::<Vec<_>>()
                        .join(":");
                    (
                        coordinate,
                        inner
                            .get(end + 1..)
                            .unwrap_or_default()
                            .trim_start_matches(')')
                            .trim(),
                    )
                }
                _ => (argument.to_owned(), ""),
            };
            dependencies.insert(key, Value::String(format!("{token} {tail}")));
            continue;
        }
        rest.push(line);
    }
    Scripted {
        rest: rest.join("\n"),
        dependencies,
    }
}

/// `text` without `//` and `/* */` comments, outside of quotes.
fn uncommented(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    let mut quote = None;
    while let Some(character) = characters.next() {
        match (quote, character) {
            (Some(open), _) if character == open => {
                quote = None;
                out.push(character);
            }
            (None, '\'' | '"') => {
                quote = Some(character);
                out.push(character);
            }
            (None, '/') if characters.peek() == Some(&'/') => {
                for next in characters.by_ref() {
                    if next == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            (None, '/') if characters.peek() == Some(&'*') => {
                characters.next();
                let mut previous = ' ';
                for next in characters.by_ref() {
                    if previous == '*' && next == '/' {
                        break;
                    }
                    previous = next;
                }
            }
            _ => out.push(character),
        }
    }
    out
}

/// A pom without its comments, its `version` elements and its descriptive elements, and
/// its `dependency` elements, which are the dependencies by `groupId:artifactId`.
fn pom_split(text: &str) -> Scripted {
    let mut text = text.to_owned();
    while let (Some(start), Some(end)) = (text.find("<!--"), text.find("-->")) {
        if end < start {
            break;
        }
        text.replace_range(start..end + 3, "");
    }
    for tag in [
        "version",
        "name",
        "description",
        "inceptionYear",
        "organization",
        "licenses",
        "developers",
        "contributors",
        "scm",
        "issueManagement",
        "ciManagement",
        "mailingLists",
    ] {
        text = without_element(&text, tag);
    }
    let mut dependencies = Declared::new();
    let mut rest = String::new();
    let mut remaining = text.as_str();
    while let Some(start) = remaining.find("<dependency>") {
        rest.push_str(&remaining[..start]);
        let block = &remaining[start..];
        let Some(end) = block.find("</dependency>") else {
            break;
        };
        let (element, tail) = block.split_at(end + "</dependency>".len());
        let key = format!(
            "{}:{}",
            element_text(element, "groupId"),
            element_text(element, "artifactId")
        );
        dependencies.insert(
            key,
            Value::String(element.split_whitespace().collect::<Vec<_>>().join(" ")),
        );
        remaining = tail;
    }
    rest.push_str(remaining);
    Scripted {
        rest: rest.split_whitespace().collect::<Vec<_>>().join(" "),
        dependencies,
    }
}

/// `text` without the elements named `tag`.
fn without_element(text: &str, tag: &str) -> String {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = String::with_capacity(text.len());
    let mut remaining = text;
    while let Some(start) = remaining.find(&open) {
        out.push_str(&remaining[..start]);
        let element = &remaining[start..];
        let Some(end) = element.find(&close) else {
            return out;
        };
        remaining = &element[end + close.len()..];
    }
    out.push_str(remaining);
    out
}

fn element_text<'a>(element: &'a str, tag: &str) -> &'a str {
    let open = format!("<{tag}>");
    element
        .split_once(open.as_str())
        .and_then(|(_, rest)| rest.split_once(&format!("</{tag}>")))
        .map_or("", |(text, _)| text.trim())
}

fn toml_value(text: &str) -> Option<Value> {
    serde_json::to_value(toml::from_str::<toml::Value>(text).ok()?).ok()
}

fn lenient_value(text: &str) -> Option<Value> {
    serde_json::to_value(serde_json_lenient::from_str::<serde_json_lenient::Value>(text).ok()?).ok()
}

/// Removes `layout`'s metadata and dependency tables from `manifest` and returns the
/// dependencies, each by the name it is imported under with the specification a version
/// edit leaves alone. What stays in `manifest` is what the package is read by.
fn split(manifest: &mut Value, layout: &Layout) -> Dependencies {
    let mut dependencies = Dependencies::default();
    for location in layout.metadata {
        take(manifest, location);
    }
    for location in layout.named {
        named(take(manifest, location), &mut dependencies.declared);
    }
    for location in layout.shared {
        named(take(manifest, location), &mut dependencies.shared);
    }
    for location in layout.requirements {
        requirements(take(manifest, location), &mut dependencies.declared);
    }
    for location in layout.groups {
        if let Some(Value::Object(groups)) = take(manifest, location) {
            for group in groups.into_values() {
                requirements(Some(group), &mut dependencies.declared);
            }
        }
    }
    if let Some(Value::Object(targets)) = manifest.get_mut("target") {
        for target in targets.values_mut() {
            for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
                named(take(target, &[table]), &mut dependencies.declared);
            }
        }
    }
    prune(manifest);
    dependencies
}

fn take(manifest: &mut Value, location: &[&str]) -> Option<Value> {
    let (last, parents) = location.split_last()?;
    let mut node = manifest;
    for key in parents {
        node = node.get_mut(*key)?;
    }
    node.as_object_mut()?.remove(*last)
}

/// Drops the objects a removal left empty, so a table that is absent on one side and
/// emptied on the other reads the same.
fn prune(node: &mut Value) {
    if let Value::Object(entries) = node {
        for entry in entries.values_mut() {
            prune(entry);
        }
        entries.retain(|_, entry| !matches!(entry, Value::Object(inner) if inner.is_empty()));
    }
}

fn named(table: Option<Value>, dependencies: &mut BTreeMap<String, Value>) {
    let Some(Value::Object(table)) = table else {
        return;
    };
    for (alias, specification) in table {
        dependencies.insert(alias, without_version(specification));
    }
}

fn requirements(list: Option<Value>, dependencies: &mut BTreeMap<String, Value>) {
    let Some(Value::Array(list)) = list else {
        return;
    };
    for requirement in list.iter().filter_map(Value::as_str) {
        let end = requirement
            .find(|character: char| {
                !(character.is_alphanumeric() || matches!(character, '-' | '_' | '.'))
            })
            .unwrap_or(requirement.len());
        dependencies.insert(requirement[..end].to_owned(), Value::Null);
    }
}

/// A dependency's specification without its version: the version names a release, and
/// the source the tree is resolved against is the same.
fn without_version(mut specification: Value) -> Value {
    match &mut specification {
        Value::Object(fields) => {
            fields.remove("version");
            if fields.is_empty() {
                Value::Null
            } else {
                specification
            }
        }
        _ => Value::Null,
    }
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
        Some(RootKind::RustModuleFile | RootKind::PythonInit) => file_name(directory(path)),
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

/// The Python files of `tree` whose import root a build path moves that both trees ask for:
/// `package-dir` names the root only while no `setup.py`, `setup.cfg` or `pdm_build.py` can
/// say otherwise and every module the manifest lists is on disk. `setup.cfg` is no source or
/// text file of the tree, so the captured build paths tell it and the changed files do not.
pub(super) fn rerooted(tree: &IndexContents, base: &WorkspaceIndex) -> BTreeSet<ProjectPath> {
    let mut moved = BTreeSet::new();
    for (path, kind) in &tree.build_paths {
        let same = base.build_paths.get(path).is_none_or(|held| held == kind);
        let path = path.0.as_str();
        if same || !(file_name(path) == "setup.cfg" || PythonExtension::split(path).is_some()) {
            continue;
        }
        let mut project = directory(path);
        while !project.is_empty()
            && !ProjectPath::new(joined(project, "pyproject.toml"))
                .is_ok_and(|manifest| tree.holds(&manifest))
        {
            project = directory(project);
        }
        moved.extend(
            tree.files
                .keys()
                .filter(|file| {
                    within(file.as_str(), project)
                        && PythonExtension::split(file.as_str()).is_some()
                })
                .cloned(),
        );
    }
    moved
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
            if ManifestKind::of(name).is_some()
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
        if let Some(kind) = ManifestKind::of(name) {
            self.widen_manifest(kind, path, placed);
            return;
        }
        let root = RootKind::of(name);
        if root == Some(RootKind::RustBuildScript) {
            self.widen_package(&self.package_directory(path), placed);
            return;
        }
        let before = self.base.source(path);
        let after = self.tree.source(path);
        match (before, after) {
            (None, None) => {}
            (Some(_), None) | (None, Some(_)) => {
                self.widen_module(path, before.is_some(), root, placed);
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

    /// A manifest edit: its package, or the importers of the dependencies it changes.
    fn widen_manifest(&self, kind: ManifestKind, path: &ProjectPath, placed: &mut Widened) {
        let directory = directory(path.as_str());
        let change = kind.change(self.base.text(path), self.tree.text(path));
        match change {
            ManifestChange::Unchanged => {}
            ManifestChange::Package => self.widen_package(directory, placed),
            ManifestChange::Dependencies { names, added } => {
                let semantics = &self.base.semantics;
                for name in &names {
                    for importer in semantics.importers_of(name) {
                        if within(&importer, directory) {
                            placed.referring.extend(ProjectPath::new(importer).ok());
                        }
                    }
                }
                self.widen_unresolved(directory, &added, placed);
            }
        }
    }

    /// An added, deleted or renamed source file: the files below the module it is, the
    /// files that declare it, and the files whose references named nothing.
    fn widen_module(
        &self,
        path: &ProjectPath,
        in_base: bool,
        root: Option<RootKind>,
        placed: &mut Widened,
    ) {
        let package = self.package_directory(path);
        if root == Some(RootKind::PythonInit) {
            self.widen_package(directory(path.as_str()), placed);
            return;
        }
        let semantics = &self.base.semantics;
        if in_base {
            for module in semantics.module_subtree(path.as_str()) {
                placed.moved.extend(ProjectPath::new(module).ok());
            }
            for declaring in semantics.declared_by(path.as_str()) {
                if ManifestKind::of(file_name(declaring)).is_none() {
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
            &package,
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

    fn widen_package(&self, directory: &str, placed: &mut Widened) {
        self.widen_below(directory, placed);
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

    const CARGO_BEFORE: &str = "[package]\nname = \"sample\"\nversion = \"0.1.0\"\n[dependencies]\nserde = \"1\"\nlocal = { path = \"../local\", version = \"=0.1.0\" }\n";

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn cargo(after: &str) -> ManifestChange {
        ManifestKind::Cargo.change(Some(CARGO_BEFORE), Some(after))
    }

    #[test]
    fn a_version_edit_changes_no_structure() {
        let after = CARGO_BEFORE
            .replace("0.1.0\"\n[dep", "0.2.0\"\ndescription = \"x\"\n[dep")
            .replace("serde = \"1\"", "serde = \"2\"")
            .replace("=0.1.0", "=0.2.0");
        assert_eq!(cargo(&after), ManifestChange::Unchanged);
    }

    #[test]
    fn an_added_dependency_names_only_itself() {
        let after = format!("{CARGO_BEFORE}tokio = \"1\"\n");
        assert_eq!(
            cargo(&after),
            ManifestChange::Dependencies {
                names: set(&["tokio"]),
                added: set(&["tokio"]),
            }
        );
    }

    #[test]
    fn a_removed_dependency_names_only_itself() {
        let after = CARGO_BEFORE.replace("serde = \"1\"\n", "");
        assert_eq!(
            cargo(&after),
            ManifestChange::Dependencies {
                names: set(&["serde"]),
                added: set(&[]),
            }
        );
    }

    #[test]
    fn a_feature_or_target_edit_changes_the_package() {
        assert_eq!(
            cargo(&format!("{CARGO_BEFORE}[features]\nextra = []\n")),
            ManifestChange::Package
        );
        assert_eq!(
            cargo(&format!("{CARGO_BEFORE}[[bin]]\nname = \"tool\"\n")),
            ManifestChange::Package
        );
    }

    #[test]
    fn a_package_json_dependency_edit_names_the_dependency() {
        let before = "{\"name\":\"a\",\"version\":\"1.0.0\",\"dependencies\":{\"left\":\"1\"}}";
        let after = "{\"name\":\"a\",\"version\":\"2.0.0\",\"dependencies\":{\"left\":\"1\",\"right\":\"1\"}}";
        assert_eq!(
            ManifestKind::PackageJson.change(Some(before), Some(after)),
            ManifestChange::Dependencies {
                names: set(&["right"]),
                added: set(&["right"]),
            }
        );
    }

    #[test]
    fn a_pyproject_version_edit_changes_no_structure() {
        let before = "[project]\nname = \"a\"\nversion = \"1\"\ndependencies = [\"requests>=2\"]\n";
        let after = "[project]\nname = \"a\"\nversion = \"2\"\ndependencies = [\"requests>=3\"]\n";
        assert_eq!(
            ManifestKind::Pyproject.change(Some(before), Some(after)),
            ManifestChange::Unchanged
        );
    }

    #[test]
    fn a_tsconfig_edit_changes_the_package() {
        let before = "{ // comment\n \"compilerOptions\": {\"strict\": true} }";
        let after = "{ \"compilerOptions\": {\"strict\": false} }";
        assert_eq!(
            ManifestKind::TsConfig.change(Some(before), Some(after)),
            ManifestChange::Package
        );
        assert_eq!(
            ManifestKind::TsConfig.change(
                Some(before),
                Some("{\"compilerOptions\":{\"strict\":true}}")
            ),
            ManifestChange::Unchanged
        );
    }

    #[test]
    fn a_renamed_dependency_alias_names_the_alias_and_the_package() {
        let before = "[package]\nname = \"sample\"\n[dependencies]\nold = { package = \"dependency\", path = \"../dependency\" }\n";
        let after = before.replace("old =", "new =");
        assert_eq!(
            ManifestKind::Cargo.change(Some(before), Some(&after)),
            ManifestChange::Dependencies {
                names: set(&["dependency", "new", "old"]),
                added: set(&["dependency", "new"]),
            }
        );
    }

    #[test]
    fn a_workspace_dependency_added_names_no_unresolved_file() {
        let before = "[workspace]\nmembers = []\n";
        let after = format!("{before}[workspace.dependencies]\nserde = \"1\"\n");
        assert_eq!(
            ManifestKind::Cargo.change(Some(before), Some(&after)),
            ManifestChange::Dependencies {
                names: set(&["serde"]),
                added: set(&[]),
            }
        );
    }

    #[test]
    fn a_gradle_version_or_comment_edit_changes_no_structure() {
        let before = "version = '1.0'\ndescription 'a'\ndependencies {\n  implementation 'com.example:lib:1.0'\n}\n";
        let after = "version = '2.0' // bumped\ndescription 'b'\ndependencies {\n  implementation(\"com.example:lib:2.0\")\n}\n";
        assert_eq!(
            ManifestKind::Gradle.change(Some(before), Some(after)),
            ManifestChange::Unchanged
        );
    }

    #[test]
    fn a_gradle_dependency_edit_names_the_dependency_and_a_plugin_edit_the_package() {
        let before =
            "plugins { id 'java' }\ndependencies {\n  implementation 'com.example:lib:1.0'\n}\n";
        let added = before.replace("1.0'\n}", "1.0'\n  api 'org.other:tool:3'\n}");
        assert_eq!(
            ManifestKind::Gradle.change(Some(before), Some(&added)),
            ManifestChange::Dependencies {
                names: set(&["org.other", "org.other:tool", "tool"]),
                added: set(&["org.other", "org.other:tool", "tool"]),
            }
        );
        assert_eq!(
            ManifestKind::Gradle.change(Some(before), Some(&before.replace("'java'", "'war'"))),
            ManifestChange::Package
        );
    }

    #[test]
    fn a_pom_version_edit_changes_no_structure_and_a_dependency_edit_names_it() {
        let dependency = |version: &str| {
            format!(
                "<dependency><groupId>g</groupId><artifactId>a</artifactId><version>{version}</version></dependency>"
            )
        };
        let pom = |version: &str, dependencies: &str| {
            format!(
                "<project><version>{version}</version><dependencies>{dependencies}</dependencies></project>"
            )
        };
        assert_eq!(
            ManifestKind::Pom.change(
                Some(&pom("1", &dependency("1"))),
                Some(&pom("2", &dependency("2")))
            ),
            ManifestChange::Unchanged
        );
        let both = format!(
            "{}{}",
            dependency("1"),
            dependency("1").replace("<artifactId>a", "<artifactId>b")
        );
        assert_eq!(
            ManifestKind::Pom.change(Some(&pom("1", &dependency("1"))), Some(&pom("1", &both))),
            ManifestChange::Dependencies {
                names: set(&["b", "g", "g:b"]),
                added: set(&["b", "g", "g:b"]),
            }
        );
    }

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
