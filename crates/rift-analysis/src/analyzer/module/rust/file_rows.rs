//! What each file gives the module preparation, held from one publication to the next.
//!
//! The module walks run whole on every preparation: their queues, their steps, and the
//! module trees they refuse never depend on what is held. Held are the rows one file gives
//! them, each with the paths it was read from. A row answers again while its own file and
//! every file it read are as they were, and no path it looked for was added or removed.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock, Weak};

use rift_protocol::identity::{SymbolAddress, SymbolPath};
use rift_syntax::{
    ByteRange, RustPreludeMacros, RustReplacedScopes, ShippedLanguage, SyntaxFacts, SyntaxLimits,
    SyntaxSymbol,
};

use super::super::{RustMacroExpansion, SelectedFile};
use super::configuration::Configurations;
use super::local_declarations::ExportedRows;
use super::{
    CargoManifests, ChildModulePath, Originals, WalkSteps, implementations, macros, module_paths,
    module_traversal_is_closed, reexports,
};
use crate::{IndexedFile, ModulePlacementInput};

/// The shared text and facts of a file.
pub(crate) type SourceWitness = (Weak<String>, Weak<SyntaxFacts>);

/// The declarations of one file by qualified name.
pub(super) type FileAnchors = Arc<BTreeMap<String, SymbolAddress>>;

type Inventory<'a> = BTreeMap<&'a str, &'a SelectedFile<'a>>;

/// A module path as one text that sorts as the path does. No name holds the separator.
pub(super) fn path_key(path: &[String]) -> String {
    path.join(SEPARATOR)
}

/// The text between two names of a [`path_key`].
pub(super) const SEPARATOR: &str = "\0";

/// The path keys of the modules above the one `key` names, the outermost first.
pub(super) fn prefixes(key: &str) -> impl DoubleEndedIterator<Item = &str> {
    key.match_indices(|letter| SEPARATOR.contains(letter))
        .map(|(end, _)| &key[..end])
}

/// The paths a row was read from beside its own file.
#[derive(Debug, Default)]
pub(super) struct Reads {
    /// Files whose text, facts or configuration it read.
    content: BTreeSet<String>,
    /// Paths it asked the inventory for.
    presence: BTreeSet<String>,
}

impl Reads {
    pub(super) fn content(&mut self, path: &str) {
        if !self.content.contains(path) {
            self.content.insert(path.to_owned());
        }
    }

    pub(super) fn presence(&mut self, path: &str) {
        if !self.presence.contains(path) {
            self.presence.insert(path.to_owned());
        }
    }

    fn heap_bytes(&self) -> usize {
        strings(self.content.iter().chain(&self.presence))
    }
}

/// The module files the `mod` items of a file name when read in one folder.
#[derive(Debug)]
struct ModuleFiles {
    reads: Reads,
    children: Vec<ChildModulePath>,
}

/// What a walk reads of a file in one folder under one textual scope.
#[derive(Debug)]
pub(super) struct ModuleRows {
    package: Option<String>,
    directory: String,
    scope: macros::Scope,
    library: bool,
    outline: bool,
    reads: Reads,
    /// The module files its `mod` items name.
    pub(super) ordinary: Vec<ChildModulePath>,
    /// Whether the configuration admits each item of `ordinary`.
    pub(super) admission: Vec<super::configuration::Admission>,
    /// The module files its conditional item chains name, with the branch's condition.
    pub(super) conditioned: Vec<(String, super::configuration::Admission)>,
    pub(super) children: Vec<macros::Child>,
    /// The macro invocations read as items.
    admitted: BTreeSet<ByteRange>,
    pub(super) exports: Vec<macros::Export>,
    statics: Vec<SyntaxSymbol>,
    /// Prelude macros textual definitions replace by the end of the file.
    pub(super) prelude: RustPreludeMacros,
    closed: OnceLock<bool>,
}

/// The child modules of a file whose conditions hold.
pub(super) struct Established<'rows> {
    items: BTreeSet<(&'rows str, &'rows [String])>,
    /// Files a branch of a conditional item chain names.
    branches: BTreeSet<&'rows str>,
}

impl Established<'_> {
    pub(super) fn contains(&self, path: &str, local: &[String]) -> bool {
        self.items.contains(&(path, local)) || self.branches.contains(path)
    }
}

impl ModuleRows {
    /// Whether `file`, which these rows are of, leaves no module source hidden.
    pub(super) fn closed(&self, file: &SelectedFile<'_>, limits: SyntaxLimits) -> bool {
        *self.closed.get_or_init(|| {
            module_traversal_is_closed(file, &self.ordinary, &self.admitted, limits)
        })
    }

    /// The files and module names the configuration places a child module at.
    pub(super) fn established(&self) -> Established<'_> {
        let items = self.ordinary.iter().zip(&self.admission);
        Established {
            items: items
                .filter(|(_, admitted)| admitted.admitted() == Some(true))
                .map(|((child, local, _), _)| (child.path.as_str(), local.as_slice()))
                .collect(),
            branches: self
                .conditioned
                .iter()
                .filter(|(_, admitted)| admitted.admitted() == Some(true))
                .map(|(path, _)| path.as_str())
                .collect(),
        }
    }

    fn heap_bytes(&self) -> usize {
        let ordinary = self
            .ordinary
            .iter()
            .map(|(child, local, _)| child.path.len() + strings(local));
        let children = self.children.iter().map(|(child, local, _)| {
            child.path.len() + strings(local) + size_of::<macros::Child>()
        });
        let conditioned = self.conditioned.iter().map(|(path, _)| path.len());
        let exports = self
            .exports
            .iter()
            .map(|(_, _, name, target, _)| name.len() + strings(target));
        ordinary
            .chain(children)
            .chain(conditioned)
            .chain(exports)
            .fold(self.reads.heap_bytes(), usize::saturating_add)
            .saturating_add(self.directory.len())
            .saturating_add(self.package.as_ref().map_or(0, String::len))
            .saturating_add(self.ordinary.len() * size_of::<ChildModulePath>())
            .saturating_add(size_of_val(self.admission.as_slice()))
            .saturating_add(size_of_val(self.conditioned.as_slice()))
            .saturating_add(self.exports.len() * size_of::<macros::Export>())
            .saturating_add(self.admitted.len() * size_of::<ByteRange>())
            .saturating_add(self.statics.len() * size_of::<SyntaxSymbol>())
    }
}

/// The declarations of a file at one module path.
#[derive(Debug)]
pub(super) struct Declarations {
    rows: Arc<ModuleRows>,
    prelude: RustPreludeMacros,
    pub(super) declared: FileAnchors,
    /// Scopes where the crate replaces a prelude attribute macro.
    pub(super) replaced: RustReplacedScopes,
    /// The declarations its macro invocations generate.
    pub(super) generated: Vec<SyntaxSymbol>,
    pub(super) expansions: BTreeMap<SymbolAddress, RustMacroExpansion>,
    pub(super) imports: reexports::Imports,
}

/// The declarations of a file once implementations stand at their types.
#[derive(Debug)]
pub(super) struct Moved {
    from: FileAnchors,
    owners: Vec<(String, SymbolPath)>,
    pub(super) anchors: FileAnchors,
    /// The [`path_key`] of each declaration that moved.
    pub(super) paths: BTreeSet<String>,
}

/// The most rows of one kind a file holds for one module path. Several crates of one name
/// can read a file at the same path in different scopes; the oldest of them is read again.
const PLACED_ROWS_MAX: usize = 8;

/// The rows of one file by the module path it was read at. A file many crates include has
/// one entry for each, and a lookup compares the rows of one alone.
type Placed<Row> = BTreeMap<Vec<String>, Vec<Arc<Row>>>;

/// What the walks read of one file.
#[derive(Debug, Default)]
struct FileModules {
    placed: Placed<ModuleRows>,
    /// The row placed last, which another module path mostly reads alike.
    last: Option<Arc<ModuleRows>>,
}

impl FileModules {
    fn find(
        &self,
        namespace: &[String],
        asked: impl Fn(&ModuleRows) -> bool,
    ) -> Option<&Arc<ModuleRows>> {
        self.placed
            .get(namespace)
            .into_iter()
            .flatten()
            .chain(&self.last)
            .find(|rows| asked(rows))
    }
}

type ByDirectory = BTreeMap<(String, Option<String>), Arc<ModuleFiles>>;

/// The rows of every file by path. A file has several of a kind when several module trees
/// read it in different folders, scopes or module paths.
#[derive(Debug, Default)]
struct Rows {
    /// By the folder the file was read in.
    module_files: BTreeMap<String, ByDirectory>,
    modules: BTreeMap<String, FileModules>,
    declarations: BTreeMap<String, Placed<Declarations>>,
    types: BTreeMap<String, Arc<implementations::FileTypes>>,
    moved: BTreeMap<String, Arc<Moved>>,
    exported: BTreeMap<String, Arc<ExportedRows>>,
}

/// The rows a publication holds, with the files and manifests they were read from.
#[derive(Debug)]
pub(crate) struct HeldRows {
    files: BTreeMap<String, SourceWitness>,
    manifests: Arc<CargoManifests>,
    /// Foreign or missing paths a module lookup depended on.
    foreign: BTreeSet<String>,
    pub(crate) spent: bool,
    rows: Rows,
}

/// The paths that differ between the held rows and the current files.
#[derive(Default)]
struct Changes {
    packages: BTreeSet<String>,
    /// Files added, removed, edited or configured otherwise.
    content: BTreeSet<String>,
    /// Files added or removed.
    presence: BTreeSet<String>,
}

impl Changes {
    /// The current files against those `held` was read from.
    #[rift_tracing::timed("analysis.rust_compare_held_rows", component = "analysis")]
    fn between(held: &HeldRows, documents: &[&IndexedFile], manifests: &CargoManifests) -> Self {
        let packages = package_changes(&held.manifests, manifests);
        let mut changes = Self {
            packages: packages
                .iter()
                .filter(|(_, changed)| **changed)
                .map(|(dir, _)| (*dir).to_owned())
                .collect(),
            ..Self::default()
        };
        let mut present = BTreeSet::new();
        for file in documents {
            let path = file.path().as_str();
            present.insert(path);
            let Some(witness) = held.files.get(path) else {
                changes.presence.insert(path.to_owned());
                changes.content.insert(path.to_owned());
                continue;
            };
            if !same_source(witness, file) || configured_otherwise(&packages, path) {
                changes.content.insert(path.to_owned());
            }
        }
        for path in held.files.keys() {
            if !present.contains(path.as_str()) {
                changes.presence.insert(path.clone());
                changes.content.insert(path.clone());
            }
        }
        changes
    }

    /// Whether a row of `path` that read `reads` is as it was.
    fn keep(&self, path: &str, reads: &Reads) -> bool {
        !self.content.contains(path)
            && apart(&self.content, &reads.content)
            && apart(&self.presence, &reads.presence)
    }
}

/// The folders with a package in one of two publications, with whether it configures its
/// files otherwise than before; empty when none does.
fn package_changes<'manifests>(
    held: &'manifests CargoManifests,
    current: &'manifests CargoManifests,
) -> BTreeMap<&'manifests str, bool> {
    let (before, now) = (held.configurations(), current.configurations());
    let packages = before.keys().chain(now.keys());
    let changes = packages
        .map(|directory| {
            let differs = before.get(directory) != now.get(directory);
            (directory.as_str(), differs)
        })
        .collect::<BTreeMap<_, _>>();
    if changes.values().any(|differs| *differs) {
        changes
    } else {
        BTreeMap::new()
    }
}

/// Whether the conditional items of the file at `path` have another configuration than
/// before: other features, another edition, or another nearest package.
fn configured_otherwise(packages: &BTreeMap<&str, bool>, path: &str) -> bool {
    if packages.is_empty() {
        return false;
    }
    let mut directory = path;
    // Each lookup removes one path segment. The nearest folder of both publications
    // decides: a package that is new or gone is in the map.
    while !directory.is_empty() {
        directory = directory.rsplit_once('/').map_or("", |(parent, _)| parent);
        if let Some(&differs) = packages.get(directory) {
            return differs;
        }
    }
    false
}

/// Whether two sets share no path, by a search of the larger for each of the smaller.
fn apart(one: &BTreeSet<String>, other: &BTreeSet<String>) -> bool {
    let (few, many) = if one.len() < other.len() {
        (one, other)
    } else {
        (other, one)
    };
    !few.iter().any(|path| many.contains(path))
}

/// Whether `file` has the text and the facts `witness` had: the same shared facts, or
/// facts of the same language read again from the same bytes.
fn same_source((source, facts): &SourceWitness, file: &IndexedFile) -> bool {
    if std::ptr::eq(facts.as_ptr(), file.syntax()) {
        return true;
    }
    let Some(prior) = facts.upgrade() else {
        return false;
    };
    prior.language() == file.syntax().language()
        && (prior
            .source_identity()
            .is_some_and(|identity| file.syntax().source_identity() == Some(identity))
            || source
                .upgrade()
                .is_some_and(|source| source.as_str() == file.source()))
}

/// The shared text and facts of `file`.
pub(crate) fn witness(file: &IndexedFile) -> SourceWitness {
    (
        Arc::downgrade(file.source_content()),
        Arc::downgrade(file.syntax_facts()),
    )
}

impl HeldRows {
    /// Whether a row sought this foreign or missing file.
    pub(crate) fn reads_foreign(&self, path: &str) -> bool {
        self.foreign.contains(path)
    }

    /// The files with a row of their modules, declarations or types that `held` lacks.
    #[cfg(test)]
    pub(crate) fn read_again(&self, held: &Self) -> Vec<&str> {
        fn lacks<Row>(rows: &Placed<Row>, held: Option<&Placed<Row>>) -> bool {
            let mut placed = rows.iter();
            !placed.all(|(module, rows)| {
                let held = held.and_then(|held| held.get(module));
                rows.iter().all(|row| {
                    let mut held = held.into_iter().flatten();
                    held.any(|held| Arc::ptr_eq(row, held))
                })
            })
        }
        let modules = self.rows.modules.iter().filter(|(path, file)| {
            let held = held.rows.modules.get(*path);
            lacks(&file.placed, held.map(|held| &held.placed))
        });
        let declarations = self.rows.declarations.iter();
        let declarations =
            declarations.filter(|(path, rows)| lacks(rows, held.rows.declarations.get(*path)));
        let types = self.rows.types.iter().filter(|(path, types)| {
            let held = held.rows.types.get(*path);
            !held.is_some_and(|held| Arc::ptr_eq(types, held))
        });
        modules
            .map(|(path, _)| path.as_str())
            .chain(declarations.map(|(path, _)| path.as_str()))
            .chain(types.map(|(path, _)| path.as_str()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// The bytes the rows hold beside the declarations they share with the preparation.
    pub(crate) fn retained_size<T: get_size2::GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        let mut bytes = strings(self.files.keys())
            .saturating_add(self.files.len() * size_of::<SourceWitness>())
            .saturating_add(strings(&self.foreign));
        let rows = &self.rows;
        for ((directory, package), files) in rows.module_files.values().flat_map(BTreeMap::iter) {
            bytes = bytes
                .saturating_add(directory.len())
                .saturating_add(package.as_ref().map_or(0, String::len));
            let (held, next) =
                rift_protocol::retained_arc_material(files, tracker, |files, tracker| {
                    let children = files
                        .children
                        .iter()
                        .map(|(child, local, _)| child.path.len() + strings(local));
                    let children = children.fold(files.reads.heap_bytes(), usize::saturating_add);
                    (children, tracker)
                });
            (bytes, tracker) = (bytes.saturating_add(held), next);
        }
        let modules = rows.modules.values().flat_map(|file| file.placed.values());
        for module in modules.flatten() {
            let (held, next) =
                rift_protocol::retained_arc_material(module, tracker, |module, tracker| {
                    (module.heap_bytes(), tracker)
                });
            (bytes, tracker) = (bytes.saturating_add(held), next);
        }
        let declarations = rows.declarations.values().flat_map(BTreeMap::values);
        for declarations in declarations.flatten() {
            let (held, next) =
                rift_protocol::retained_arc_material(declarations, tracker, |rows, tracker| {
                    let (anchors, tracker) = anchors_material(&rows.declared, tracker);
                    let named = (rows.generated.len() * size_of::<SyntaxSymbol>())
                        .saturating_add(rows.imports.heap_bytes());
                    (anchors.saturating_add(named), tracker)
                });
            (bytes, tracker) = (bytes.saturating_add(held), next);
        }
        for types in rows.types.values() {
            let (held, next) =
                rift_protocol::retained_arc_material(types, tracker, |types, tracker| {
                    (types.heap_bytes(), tracker)
                });
            (bytes, tracker) = (bytes.saturating_add(held), next);
        }
        for moved in rows.moved.values() {
            let (held, next) =
                rift_protocol::retained_arc_material(moved, tracker, |moved, tracker| {
                    let (from, tracker) = anchors_material(&moved.from, tracker);
                    let (anchors, tracker) = anchors_material(&moved.anchors, tracker);
                    let names = strings(moved.owners.iter().map(|(name, _)| name))
                        .saturating_add(strings(&moved.paths));
                    (from.saturating_add(anchors).saturating_add(names), tracker)
                });
            (bytes, tracker) = (bytes.saturating_add(held), next);
        }
        for exported in rows.exported.values() {
            let (held, next) =
                rift_protocol::retained_arc_material(exported, tracker, |exported, tracker| {
                    (exported.heap_bytes(), tracker)
                });
            (bytes, tracker) = (bytes.saturating_add(held), next);
        }
        (bytes, tracker)
    }
}

fn anchors_material<T: get_size2::GetSizeTracker>(anchors: &FileAnchors, tracker: T) -> (usize, T) {
    rift_protocol::retained_arc_material(anchors, tracker, |anchors, tracker| {
        rift_protocol::retained_map_material(
            anchors,
            tracker,
            get_size2::GetSize::get_heap_size_with_tracker,
        )
    })
}

/// The bytes of `texts` with one text's own size each.
pub(super) fn strings<'a>(texts: impl IntoIterator<Item = &'a String>) -> usize {
    texts
        .into_iter()
        .map(|text| text.len().saturating_add(size_of::<String>()))
        .fold(0, usize::saturating_add)
}

/// The rows one preparation reads: those `held` still answers, and those read anew.
#[derive(Default)]
pub(crate) struct FileRows<'held> {
    held: Option<&'held Rows>,
    changes: Changes,
    made: Rows,
    /// What the rows read that made place for others ([`PLACED_ROWS_MAX`]).
    replaced_reads: BTreeSet<String>,
    /// The time each kind of row took to read.
    pub(super) times: WalkSteps,
    pub(super) spent: bool,
}

impl<'held> FileRows<'held> {
    /// Rows that start from those `held` was left with. The publications must agree on
    /// the namespace, the target and the syntax limits.
    pub(crate) fn after(
        held: Option<&'held HeldRows>,
        documents: &[&IndexedFile],
        manifests: &CargoManifests,
    ) -> Self {
        Self {
            held: held.map(|held| &held.rows),
            changes: held.map_or_else(Changes::default, |held| {
                Changes::between(held, documents, manifests)
            }),
            ..Self::default()
        }
    }

    /// The rows this preparation read, for the next publication.
    #[rift_tracing::timed("analysis.rust_keep_rows", component = "analysis")]
    pub(crate) fn into_held(
        self,
        documents: &[&IndexedFile],
        manifests: &Arc<CargoManifests>,
    ) -> HeldRows {
        let files = documents
            .iter()
            .map(|file| (file.path().as_str().to_owned(), witness(file)))
            .collect();
        let walked = self
            .made
            .modules
            .keys()
            .chain(self.made.module_files.keys());
        let modules = self.made.module_files.values().flat_map(BTreeMap::values);
        let mut read = self
            .made
            .modules
            .values()
            .flat_map(|file| file.placed.values())
            .flatten()
            .flat_map(|rows| rows.reads.content.iter().chain(&rows.reads.presence))
            .chain(modules.flat_map(|row| &row.reads.presence))
            .chain(walked)
            .chain(&self.replaced_reads)
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        for file in documents {
            if ShippedLanguage::of(file.syntax().language()) == Some(ShippedLanguage::Rust) {
                read.remove(file.path().as_str());
            }
        }
        let foreign = read.into_iter().map(str::to_owned).collect();
        HeldRows {
            files,
            manifests: Arc::clone(manifests),
            foreign,
            spent: self.spent,
            rows: self.made,
        }
    }

    /// The module files the `mod` items of `file` name when read in `directory`.
    pub(super) fn module_files(
        &mut self,
        (file, directory): (&SelectedFile<'_>, &str),
        inventory: &BTreeMap<&str, &SelectedFile<'_>>,
        limits: SyntaxLimits,
        configurations: &Configurations<'_>,
    ) -> Vec<ChildModulePath> {
        self.files_of((file, directory), inventory, limits, configurations)
            .children
            .clone()
    }

    fn files_of(
        &mut self,
        (file, directory): (&SelectedFile<'_>, &str),
        inventory: &BTreeMap<&str, &SelectedFile<'_>>,
        limits: SyntaxLimits,
        configurations: &Configurations<'_>,
    ) -> Arc<ModuleFiles> {
        let path = file.path.as_str();
        let key = (
            directory.to_owned(),
            configurations.package().map(str::to_owned),
        );
        let made = self.made.module_files.get(path);
        if let Some(files) = made.and_then(|files| files.get(&key)) {
            return Arc::clone(files);
        }
        let held = self
            .held
            .and_then(|held| held.module_files.get(path)?.get(&key))
            .filter(|files| {
                configurations
                    .package()
                    .is_none_or(|package| !self.changes.packages.contains(package))
                    && self.changes.keep(path, &files.reads)
            })
            .cloned();
        let files = held.unwrap_or_else(|| {
            let reads = RefCell::new(Reads::default());
            let children = module_paths(
                file,
                directory,
                &|path| {
                    reads.borrow_mut().presence(path);
                    inventory.contains_key(path)
                },
                limits,
                &configurations.file(path),
            );
            Arc::new(ModuleFiles {
                reads: reads.into_inner(),
                children,
            })
        });
        self.made
            .module_files
            .entry(path.to_owned())
            .or_default()
            .insert(key, Arc::clone(&files));
        files
    }

    /// What a walk reads of `file` in `directory` under `scope` at module `namespace`,
    /// which finds the rows again and is no part of them. Without `outline` the
    /// modules its `mod` items name stay out, as for one more module path of a file.
    pub(super) fn module<'a>(
        &mut self,
        (file, namespace): (&'a SelectedFile<'a>, &[String]),
        (directory, scope, library, outline): (&str, &macros::Scope, bool, bool),
        (inventory, originals, configurations): (
            &'a Inventory<'a>,
            &'a Originals<'a>,
            &Configurations<'_>,
        ),
        limits: SyntaxLimits,
    ) -> Arc<ModuleRows> {
        let path = file.path.as_str();
        let asked = |rows: &ModuleRows| {
            rows.package.as_deref() == configurations.package()
                && rows.library == library
                && rows.outline == outline
                && rows.directory == directory
                // A leaf without macro invocations only carries the prelude names.
                && (rows.scope == *scope
                    || (rows.children.is_empty()
                        && rows.ordinary.is_empty()
                        && rows.scope.prelude_macros() == scope.prelude_macros()
                        && !file.source.contains('!')))
        };
        let made = self.made.modules.get(path);
        let made = made.and_then(|file| {
            let mut placed = file.placed.get(namespace).into_iter().flatten();
            placed.find(|rows| asked(rows))
        });
        if let Some(rows) = made {
            return Arc::clone(rows);
        }
        let made = self.made.modules.get(path);
        let held = made
            .and_then(|file| file.last.as_ref().filter(|rows| asked(rows)))
            .or_else(|| {
                self.held?.modules.get(path)?.find(namespace, |rows| {
                    asked(rows)
                        && configurations
                            .package()
                            .is_none_or(|package| !self.changes.packages.contains(package))
                        && self.changes.keep(path, &rows.reads)
                })
            })
            .cloned();
        let rows = held.unwrap_or_else(|| {
            let configuration = configurations.file(path);
            let mut reads = Reads::default();
            let mut ordinary = Vec::new();
            if outline {
                let started = std::time::Instant::now();
                let files = self.files_of((file, directory), inventory, limits, configurations);
                for path in &files.reads.presence {
                    reads.presence(path);
                }
                ordinary.clone_from(&files.children);
                super::retain_selected_module_routes(file, &configuration, &mut ordinary);
                self.times.module_children += started.elapsed();
            }
            let statics = WalkSteps::time(&mut self.times.thread_locals, || {
                super::thread_locals::collect(file, &configuration, scope, library, limits)
            });
            let reads = RefCell::new(reads);
            let mut admitted = BTreeSet::new();
            let (mut exports, mut conditioned) = (Vec::new(), Vec::new());
            let (children, defined) = WalkSteps::time(&mut self.times.macro_children, || {
                macros::children(
                    file,
                    directory,
                    inventory,
                    originals,
                    (scope.clone(), &mut admitted, &mut exports, &mut conditioned),
                    limits,
                    (library, &ordinary, configurations, &reads),
                )
            });
            Arc::new(ModuleRows {
                package: configurations.package().map(str::to_owned),
                directory: directory.to_owned(),
                scope: scope.clone(),
                library,
                outline,
                reads: reads.into_inner(),
                admission: ordinary
                    .iter()
                    .map(|(_, _, item)| configuration.admission(file.syntax, file.source, *item))
                    .collect(),
                ordinary,
                conditioned: conditioned
                    .into_iter()
                    .map(|(child, condition)| (child, configuration.conditions(&condition)))
                    .collect(),
                children,
                admitted,
                exports,
                statics,
                prelude: scope.prelude_macros().union(defined.attributes_only()),
                closed: OnceLock::new(),
            })
        });
        let file = self.made.modules.entry(path.to_owned()).or_default();
        if let Some(replaced) = place(&mut file.placed, namespace, &rows) {
            let reads = &replaced.reads;
            self.replaced_reads
                .extend(reads.content.iter().chain(&reads.presence).cloned());
        }
        file.last = Some(Arc::clone(&rows));
        rows
    }

    /// The declarations of `file` at module `namespace`, read under `rows` where its crate
    /// replaces the prelude macros of `prelude`.
    pub(super) fn declarations(
        &mut self,
        input: &ModulePlacementInput<'_>,
        file: &SelectedFile<'_>,
        (namespace, rows, prelude): (&[String], &Arc<ModuleRows>, RustPreludeMacros),
        configurations: &Configurations<'_>,
    ) -> Arc<Declarations> {
        let path = file.path.as_str();
        // Rows of the module that are held are the ones these declarations were read under.
        let asked = |held: &Declarations| Arc::ptr_eq(&held.rows, rows) && held.prelude == prelude;
        let find = |rows: &Rows| {
            let placed = rows.declarations.get(path)?.get(namespace)?;
            placed.iter().find(|held| asked(held)).cloned()
        };
        if let Some(declarations) = find(&self.made) {
            return declarations;
        }
        let held = self.held.and_then(find);
        let declarations = held.unwrap_or_else(|| {
            WalkSteps::time(&mut self.times.declarations, || {
                let configuration = configurations.file(path);
                let (declared, replaced, generated, expansions) = super::file_declarations(
                    (input, file, namespace, (&rows.admitted, prelude)),
                    rows.statics.clone(),
                    &configuration,
                );
                Arc::new(Declarations {
                    rows: Arc::clone(rows),
                    prelude,
                    imports: reexports::imports(file, namespace, &declared, &configuration),
                    declared: Arc::new(declared),
                    replaced,
                    generated,
                    expansions,
                })
            })
        });
        let placed = self.made.declarations.entry(path.to_owned()).or_default();
        place(placed, namespace, &declarations);
        declarations
    }

    /// The type declarations, imports and written owners of the file at `path`, whose
    /// module and `anchors` are those `current` finds held rows to have.
    pub(super) fn types(
        &mut self,
        path: &str,
        current: impl Fn(&implementations::FileTypes) -> bool,
        read: impl FnOnce() -> implementations::FileTypes,
    ) -> Arc<implementations::FileTypes> {
        let types = self
            .unchanged(path, |held| &held.types)
            .filter(|types| current(types))
            .unwrap_or_else(|| Arc::new(read()));
        self.made.types.insert(path.to_owned(), Arc::clone(&types));
        types
    }

    /// The declarations `from` of the file at `path` with the implementations `owners`
    /// names moved to their types, as `place` moves them.
    pub(super) fn moved(
        &mut self,
        path: &str,
        from: &FileAnchors,
        owners: Vec<(String, SymbolPath)>,
        place: impl FnOnce(&FileAnchors, &[(String, SymbolPath)]) -> (FileAnchors, BTreeSet<String>),
    ) -> FileAnchors {
        let held = self.held.and_then(|held| held.moved.get(path));
        let moved = held
            .filter(|held| Arc::ptr_eq(&held.from, from) && held.owners == owners)
            .map_or_else(
                || {
                    let (anchors, paths) = place(from, &owners);
                    Arc::new(Moved {
                        from: Arc::clone(from),
                        owners,
                        anchors,
                        paths,
                    })
                },
                Arc::clone,
            );
        let anchors = Arc::clone(&moved.anchors);
        self.made.moved.insert(path.to_owned(), moved);
        anchors
    }

    /// The declared names and imports already collected for implementation placement.
    pub(super) fn type_rows(&self) -> &BTreeMap<String, Arc<implementations::FileTypes>> {
        &self.made.types
    }

    /// Paths of anchors moved outside the module of this file.
    pub(super) fn moved_paths(&self, path: &str, anchors: &FileAnchors) -> Option<Vec<String>> {
        if let Some(moved) = self.made.moved.get(path) {
            return Arc::ptr_eq(&moved.anchors, anchors)
                .then(|| moved.paths.iter().cloned().collect());
        }
        let mut placed = self.made.declarations.get(path)?.values().flatten();
        placed
            .any(|rows| Arc::ptr_eq(&rows.declared, anchors))
            .then(Vec::new)
    }

    /// The declarations of the file at `path` that re-exports can name.
    pub(super) fn exported(
        &mut self,
        path: &str,
        current: impl Fn(&ExportedRows) -> bool,
        read: impl FnOnce() -> ExportedRows,
    ) -> Arc<ExportedRows> {
        let exported = self
            .unchanged(path, |held| &held.exported)
            .filter(|exported| current(exported))
            .unwrap_or_else(|| Arc::new(read()));
        self.made
            .exported
            .insert(path.to_owned(), Arc::clone(&exported));
        exported
    }

    /// The held row of a file whose own text and configuration are as they were.
    fn unchanged<Row: 'held>(
        &self,
        path: &str,
        rows: impl FnOnce(&'held Rows) -> &'held BTreeMap<String, Arc<Row>>,
    ) -> Option<Arc<Row>> {
        if self.changes.content.contains(path) {
            return None;
        }
        rows(self.held?).get(path).cloned()
    }
}

/// Places `row` at `namespace`, and answers the row that made place for it.
fn place<Row>(rows: &mut Placed<Row>, namespace: &[String], row: &Arc<Row>) -> Option<Arc<Row>> {
    let rows = rows.entry(namespace.to_vec()).or_default();
    let replaced = (rows.len() == PLACED_ROWS_MAX).then(|| rows.remove(0));
    rows.push(Arc::clone(row));
    replaced
}
