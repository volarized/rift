//! The module files each crate selects, carried from publication to publication.
//!
//! Cargo gives the package name to the library and to the binary at `src/main.rs`, and
//! targets of several packages may share one name, or the name of another package's
//! library. Each crate keeps its name in its addresses, but resolves `crate::` paths in
//! its own module tree and reaches a library only through that library's name. Files of a
//! target's tree are looked up under a key that no crate name spells; a file a library
//! and a target declare with `mod` stays in each. Files under a library's own name have
//! no key.
//!
//! Several files at one module path are `#[path]` alternatives, or the modules of crates
//! that share a name. Each crate selects among them with its own `mod` items: only the
//! file an active item of that crate names, with `#[path]` or at the place rustc reads a
//! plain `mod` item from, contributes resolved facts and endpoints there, and a file no
//! crate selects keeps its declarations alone. A crate whose selection is unknown (no
//! active item, an unknown condition, or an inline module with a `#[path]` of its own)
//! admits none of the alternatives.
//!
//! What a file states about modules follows from that file alone. The selection at one
//! module path follows from the files there, from the `mod` items that name the path, and
//! from the keys of the files with these items. An update therefore selects again at the
//! paths a changed file has or names, before and after, and then at the paths named by
//! each file whose own result changed. A `mod` item names a path below the module of its
//! file, so selecting from short to long paths settles each path once.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use get_size2::{GetSize, GetSizeTracker};
use rift_core::ProjectPath;
use rift_protocol::retained_arc_material;
use rift_syntax::{RustModulePath, RustSymbolKind, ShippedLanguage, SyntaxSymbol};

use super::sorted_map::SortedMap;
use super::{File, Target};

/// What an update still has to select, and what it changed.
#[derive(Default)]
struct Pending {
    /// The module paths to select at, the shortest first.
    modules: BTreeSet<(usize, Vec<String>)>,
    /// Whether each file the update decided again was left out, with its earlier crate keys.
    files: BTreeMap<ProjectPath, (bool, bool, Option<Vec<String>>)>,
}

/// The files whose crate keys an update changed, each with its earlier ones.
pub(in crate::static_resolution) type Rekeyed = BTreeMap<ProjectPath, Option<Vec<String>>>;

/// What an update decided differently for single files.
#[derive(Debug, Default)]
pub(in crate::static_resolution) struct Reselected {
    pub(in crate::static_resolution) keys: Rekeyed,
    /// Files whose other placements changed crate keys.
    pub(super) projected: BTreeSet<ProjectPath>,
    /// The files that are left out now and were not, or the reverse.
    pub(in crate::static_resolution) admission: BTreeSet<ProjectPath>,
}

/// What one file states about modules.
#[derive(Debug, PartialEq, Eq)]
struct FileModules {
    /// The module of the file; empty without an established one.
    base: Vec<String>,
    /// Its `mod` items without a body.
    items: Vec<ModuleItem>,
    /// The modules its conditional item chains declare in no branch the configuration is
    /// known to admit.
    chained: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct ModuleItem {
    module: Vec<String>,
    /// Whether the configuration can admit the item.
    active: crate::analyzer::module::RustAdmission,
    file: NamedFile,
}

impl ModuleItem {
    /// The build of the declaring crate that selects this module.
    fn key_in(&self, key: &str) -> Option<String> {
        if self.active.admitted() == Some(false)
            || (super::test_build::is_test(key) && self.active.test != Some(true))
        {
            return None;
        }
        Some(if self.active.test_only() {
            super::test_build::test_key(key)
        } else {
            key.to_owned()
        })
    }
}

/// The file a `mod` item names, as far as its own file states it.
#[derive(Debug, PartialEq, Eq)]
enum NamedFile {
    /// The item or a module around it has a condition, or a path the source leaves open.
    Unknown,
    /// The place a literal `#[path]` names.
    Written(String),
    /// The two places rustc reads a literal `#[path]` inside inline modules from.
    WrittenInline([String; 2]),
    /// The places rustc reads a plain `mod` item from.
    Plain(Vec<String>),
}

impl FileModules {
    fn of(file: &File<'_>) -> Self {
        let base = file.document.placement.module_path();
        let mut items: Vec<_> = file
            .document
            .facts
            .symbols()
            .iter()
            .filter(|symbol| {
                RustSymbolKind::Module.matches(symbol.kind) && symbol.body_range.is_none()
            })
            .filter_map(|symbol| {
                let target = Target {
                    file: file.document,
                    symbol,
                };
                let module = target.admitted_path()?;
                // The order of the selection rests on this. An item that named its own
                // module or one above would not select again when its file changes, and
                // the update would keep an earlier selection there.
                debug_assert!(
                    module.len() > base.len() && module.starts_with(base),
                    "a `mod` item of {} at {base:?} names {module:?}",
                    file.document.path.as_str(),
                );
                Some(ModuleItem {
                    module,
                    active: file.item_admission(symbol.item_range.start),
                    file: NamedFile::of(file, symbol).unwrap_or(NamedFile::Unknown),
                })
            })
            .collect();
        if !base.is_empty() {
            for (&name, &active) in &file.chain_modules {
                if active.admitted() == Some(true) && active.normal != active.test {
                    let mut module = base.to_vec();
                    module.push(name.to_owned());
                    items.push(ModuleItem {
                        module,
                        active,
                        file: NamedFile::Plain(
                            chained_places(file.document.path.as_str(), name).collect(),
                        ),
                    });
                }
            }
        }
        Self {
            base: base.to_vec(),
            items,
            chained: file
                .chain_modules
                .iter()
                .filter(|(_, admitted)| admitted.admitted() != Some(true))
                .map(|(name, _)| (*name).to_owned())
                .collect(),
        }
    }

    /// The bytes behind the lists, without the lists of the index.
    fn heap_bytes(&self) -> usize {
        let items = self.items.iter().map(|item| {
            size_of::<ModuleItem>()
                .saturating_add(path_bytes(&item.module))
                .saturating_add(match &item.file {
                    NamedFile::Unknown => 0,
                    NamedFile::Written(path) => path.len(),
                    NamedFile::WrittenInline(paths) => path_bytes(paths),
                    NamedFile::Plain(paths) => path_bytes(paths),
                })
        });
        path_bytes(&self.base)
            .saturating_add(path_bytes(&self.chained))
            .saturating_add(items.fold(0, usize::saturating_add))
    }
}

fn path_bytes(path: &[String]) -> usize {
    path.iter().fold(size_of_val(path), |bytes, part| {
        bytes.saturating_add(part.len())
    })
}

impl NamedFile {
    fn of(file: &File<'_>, symbol: &SyntaxSymbol) -> Option<Self> {
        if file.item_admission(symbol.item_range.start).admitted() != Some(true) {
            return None;
        }
        Self::written(file, symbol, false)
    }

    fn written(file: &File<'_>, symbol: &SyntaxSymbol, conditional: bool) -> Option<Self> {
        let inline = inline_modules(file, symbol, conditional)?;
        let folders = module_folders(file, &inline)?;
        match &symbol.module_path {
            Some(RustModulePath::Literal { path, .. }) => {
                let file = |folder: &str| {
                    let file = RustModulePath::source_file(folder, path)?;
                    Some(file.as_str().to_owned())
                };
                let [first, second] = &folders;
                let (first, second) = (file(first)?, file(second)?);
                Some(if inline.is_empty() {
                    Self::Written(first)
                } else {
                    Self::WrittenInline([first, second])
                })
            }
            None | Some(RustModulePath::Absent) => {
                let module = symbol.name.as_str();
                let places = folders.into_iter().flat_map(|folder| {
                    [
                        format!("{folder}{module}.rs"),
                        format!("{folder}{module}/mod.rs"),
                    ]
                });
                Some(Self::Plain(places.collect()))
            }
            Some(RustModulePath::Conditional { .. } | RustModulePath::Unknown) => None,
        }
    }

    /// The file the item selects among the files `paths` at its module path; `None` when
    /// its selection is unknown or ambiguous. A literal path selects its file even when
    /// that is not among them.
    fn among(&self, paths: &[&ProjectPath]) -> Option<&str> {
        let present = |places: &[String]| {
            let mut found = paths
                .iter()
                .filter_map(|path| places.iter().position(|place| place == path.as_str()));
            (found.next(), found.next().is_some())
        };
        match self {
            Self::Unknown => None,
            Self::Written(path) => Some(path),
            Self::WrittenInline(places) => match present(places) {
                (_, true) => None,
                (found, false) => places.get(found.unwrap_or(0)).map(String::as_str),
            },
            Self::Plain(places) => match present(places) {
                (Some(found), false) => places.get(found).map(String::as_str),
                _ => None,
            },
        }
    }
}

/// The physical file selected by this outline if its predicate holds.
pub(in crate::static_resolution) fn conditional_file(
    file: &File<'_>,
    symbol: &SyntaxSymbol,
    paths: &[&ProjectPath],
) -> Option<String> {
    Some(
        NamedFile::written(file, symbol, true)?
            .among(paths)?
            .to_owned(),
    )
}

/// The names of the inline modules around a `mod` item, outermost first. `None` when one
/// of them has a `#[path]` or a condition, or is no single module of the file: the folder
/// they name is unknown.
fn inline_modules<'a, 'source: 'a>(
    file: &File<'source>,
    symbol: &'a SyntaxSymbol,
    conditional: bool,
) -> Option<Vec<&'a str>> {
    let mut names = Vec::new();
    let mut container = symbol.container.as_deref();
    while let Some(qualified) = container {
        let module = file.qualified_target(qualified)?.symbol;
        if !RustSymbolKind::Module.matches(module.kind)
            || module.body_range.is_none()
            || !matches!(module.module_path, None | Some(RustModulePath::Absent))
            || (!conditional && file.conditional(module.item_range))
        {
            return None;
        }
        names.push(module.name.as_str());
        container = module.container.as_deref();
    }
    names.reverse();
    Some(names)
}

/// The two folders rustc may read the module files of `file` from below the inline
/// modules `inline`, each with its trailing slash: the folder of the file, as for a crate
/// root or a `mod.rs`, then the folder named after the file.
fn module_folders(file: &File<'_>, inline: &[&str]) -> Option<[String; 2]> {
    let path = file.document.path.as_str();
    let (directory, name) = path
        .rsplit_once('/')
        .map_or(("", path), |(directory, name)| (directory, name));
    let stem = name.strip_suffix(".rs")?;
    let folder = |parts: &[&str]| {
        parts
            .iter()
            .chain(inline)
            .filter(|part| !part.is_empty())
            .flat_map(|part| [*part, "/"])
            .collect::<String>()
    };
    Some([folder(&[directory]), folder(&[directory, stem])])
}

/// The places a module `name` that a conditional chain of the file `parent` declares can
/// have its file at.
fn chained_places(parent: &str, name: &str) -> impl Iterator<Item = String> {
    let folder = parent
        .rsplit_once('/')
        .map_or("", |(directory, _)| directory);
    [
        parent.strip_suffix("/mod.rs"),
        parent.strip_suffix(".rs"),
        Some(folder),
    ]
    .into_iter()
    .flatten()
    .flat_map(move |directory| {
        let stem = if directory.is_empty() {
            name.to_owned()
        } else {
            format!("{directory}/{name}")
        };
        [format!("{stem}.rs"), format!("{stem}/mod.rs")]
    })
}

/// The files with one module path, and the files with a `mod` item that names it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ModuleFiles {
    here: BTreeSet<ProjectPath>,
    declarers: BTreeSet<ProjectPath>,
}

/// The files that declare a module in a conditional chain, with its name.
type ChainParents = BTreeSet<(ProjectPath, String)>;

/// The module selection of one publication, with what an update of it reads.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::static_resolution) struct ModuleSelection {
    files: SortedMap<ProjectPath, Arc<FileModules>>,
    modules: SortedMap<Vec<String>, Arc<ModuleFiles>>,
    /// The chains by the places their modules can have a file at.
    chains: SortedMap<String, Arc<ChainParents>>,
    /// The crate key of each target root that shares its crate name.
    roots: BTreeMap<ProjectPath, Vec<String>>,
    /// The files no crate selects, and those a conditional chain declares in a branch the
    /// configuration does not admit or leaves unknown. They keep their declarations and
    /// contribute no resolved facts or endpoints. A module an ordinary `mod` item also
    /// declares keeps that item's admission.
    left_out: BTreeSet<ProjectPath>,
    normal_only: BTreeSet<ProjectPath>,
    /// The crate keys a file is declared under, its own crate first, for the files of a
    /// target that shares its crate name with another crate.
    keys: BTreeMap<ProjectPath, Vec<String>>,
    /// The `mod` items without a body in all files.
    items: usize,
    /// The bytes of `files` and of the index over it.
    bytes: usize,
}

impl ModuleSelection {
    /// The selection over `files`, whose target roots have the crate keys `roots`: built
    /// from the selection of the previous publication and the paths of the files that were
    /// added, removed or changed since, or else from every file. The second result names
    /// what the update decided differently.
    pub(super) fn updated(
        previous: Option<(&Self, &[ProjectPath])>,
        files: &BTreeMap<&str, File<'_>>,
        roots: BTreeMap<ProjectPath, Vec<String>>,
    ) -> (Self, Reselected) {
        let mut selection = previous.map(|(held, _)| held.clone()).unwrap_or_default();
        let mut pending = Pending::default();
        let rust = |file: &&File<'_>| file.language == Some(ShippedLanguage::Rust);
        if let Some((_, changed)) = previous {
            for path in changed {
                let file = files.get(path.as_str()).filter(rust);
                selection.replace(path, file.map(FileModules::of), &mut pending);
            }
        } else {
            for file in files.values().filter(rust) {
                selection.replace(
                    file.document.path,
                    Some(FileModules::of(file)),
                    &mut pending,
                );
            }
        }
        selection.place_roots(roots, &mut pending);
        while let Some((_, module)) = pending.modules.pop_first() {
            selection.select(&module, &mut pending);
        }
        let mut reselected = Reselected::default();
        for (path, (left_out, normal_only, keys)) in pending.files {
            if selection.left_out.contains(&path) != left_out
                || selection.normal_only.contains(&path) != normal_only
            {
                reselected.admission.insert(path.clone());
            }
            if selection.keys.get(&path) != keys.as_ref() {
                reselected.keys.insert(path, keys);
            }
        }
        (selection, reselected)
    }

    /// Whether the file at `path` contributes no resolved facts.
    pub(super) fn leaves_out(&self, path: &str) -> bool {
        self.left_out.contains(path)
    }

    /// The crate key of the module that declares this placement. Below a shared
    /// file, its nearest declaring ancestor with a physical placement supplies it.
    pub(super) fn projected_key(&self, path: &ProjectPath, module: &[String]) -> Option<String> {
        let name = module.first()?;
        for length in (2..=module.len()).rev() {
            let Some(at) = self.modules.get(&module[..length]) else {
                continue;
            };
            if at.declarers.is_empty() {
                continue;
            }
            let mut selected = None;
            for parent in &at.declarers {
                let items = self.files.get(parent)?.items.iter().filter(|item| {
                    item.module == module[..length]
                        && (length < module.len()
                            || item.file.among(&[path]) == Some(path.as_str()))
                });
                for item in items {
                    let key = match self.keys.get(parent).map(Vec::as_slice) {
                        None => name,
                        Some([key]) => key,
                        Some(_) => return None,
                    };
                    if self.normal_only.contains(parent) && item.active.test_only() {
                        continue;
                    }
                    let Some(key) = item.key_in(key) else {
                        continue;
                    };
                    if key != *name && !key.strip_prefix(name)?.starts_with('@') {
                        return None;
                    }
                    if selected.as_ref().is_some_and(|earlier| earlier != &key) {
                        return None;
                    }
                    selected = Some(key);
                }
            }
            return selected.filter(|key| key != name);
        }
        None
    }

    pub(super) fn normal_only(&self) -> impl Iterator<Item = &ProjectPath> {
        self.normal_only.iter()
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = (&ProjectPath, &Vec<String>)> {
        self.keys.iter()
    }

    /// The work of this selection, the same for an update as for a selection built from
    /// every file.
    pub(super) fn used(&self) -> usize {
        self.items.saturating_add(self.modules.iter().count())
    }

    fn replace(&mut self, path: &ProjectPath, stated: Option<FileModules>, pending: &mut Pending) {
        let held = self.files.get(path).map(Arc::clone);
        if held.as_deref() == stated.as_ref() {
            return;
        }
        if let Some(held) = held {
            self.files.remove(path);
            let earlier = (
                self.left_out.remove(path),
                self.normal_only.remove(path),
                self.keys.remove(path),
            );
            pending.files.entry(path.clone()).or_insert(earlier);
            self.items = self.items.saturating_sub(held.items.len());
            self.bytes = self.bytes.saturating_sub(Self::charge(path, &held));
            self.index(path, &held, false, pending);
        }
        if let Some(stated) = stated {
            self.items = self.items.saturating_add(stated.items.len());
            self.bytes = self.bytes.saturating_add(Self::charge(path, &stated));
            self.index(path, &stated, true, pending);
            self.files.insert(path.clone(), Arc::new(stated));
        }
    }

    /// The rows of a file and about as much again for its places in the index.
    fn charge(path: &ProjectPath, stated: &FileModules) -> usize {
        stated
            .heap_bytes()
            .saturating_add(path.as_str().len())
            .saturating_add(size_of::<FileModules>())
            .saturating_add(size_of::<ModuleFiles>())
            .saturating_mul(2)
    }

    /// Adds what the file at `path` states to the index, or takes it out, and notes the
    /// module paths it can decide.
    fn index(
        &mut self,
        path: &ProjectPath,
        stated: &FileModules,
        added: bool,
        pending: &mut Pending,
    ) {
        // Files without a module are no alternatives of each other.
        if !stated.base.is_empty() {
            self.edit_module(&stated.base, pending, |module| {
                edit(&mut module.here, path.clone(), added);
            });
        }
        for item in &stated.items {
            self.edit_module(&item.module, pending, |module| {
                edit(&mut module.declarers, path.clone(), added);
            });
        }
        for name in &stated.chained {
            for place in chained_places(path.as_str(), name) {
                if let Some(file) = self.files.get(place.as_str()) {
                    note(pending, &file.base);
                }
                let mut parents = self
                    .chains
                    .get(&place)
                    .map(|parents| ChainParents::clone(parents))
                    .unwrap_or_default();
                edit(&mut parents, (path.clone(), name.clone()), added);
                if parents.is_empty() {
                    self.chains.remove(&place);
                } else {
                    self.chains.insert(place, Arc::new(parents));
                }
            }
        }
    }

    fn edit_module(
        &mut self,
        path: &[String],
        pending: &mut Pending,
        edit: impl FnOnce(&mut ModuleFiles),
    ) {
        note(pending, path);
        let mut module = self
            .modules
            .get(path)
            .map(|module| ModuleFiles::clone(module))
            .unwrap_or_default();
        edit(&mut module);
        if module == ModuleFiles::default() {
            self.modules.remove(path);
        } else {
            self.modules.insert(path.to_vec(), Arc::new(module));
        }
    }

    /// Takes the crate keys of the target roots over.
    fn place_roots(&mut self, roots: BTreeMap<ProjectPath, Vec<String>>, pending: &mut Pending) {
        let earlier = std::mem::replace(&mut self.roots, roots);
        let differing = earlier
            .keys()
            .chain(self.roots.keys())
            .filter(|path| earlier.get(*path) != self.roots.get(*path))
            .cloned()
            .collect::<BTreeSet<_>>();
        for path in differing {
            if let Some(file) = self.files.get(&path) {
                note(pending, &file.base);
            }
        }
        // No module path leads to a file without one.
        let unplaced = earlier
            .into_keys()
            .chain(self.roots.keys().cloned())
            .filter(|path| {
                self.files
                    .get(path)
                    .is_some_and(|file| file.base.is_empty())
            })
            .collect::<BTreeSet<_>>();
        for path in unplaced {
            let keys = self.roots.get(&path).cloned();
            self.settle(&path, false, false, keys, pending);
        }
    }

    /// Selects among the files at one module path.
    fn select(&mut self, module: &[String], pending: &mut Pending) {
        let Some(at) = self.modules.get(module).map(Arc::clone) else {
            return;
        };
        let mut results = at
            .here
            .iter()
            .map(|path| {
                let left_out = at.declarers.is_empty() && self.only_chained(path, module);
                (path, (left_out, false, self.roots.get(path).cloned()))
            })
            .collect::<BTreeMap<_, _>>();
        // A crate root is no `mod` item's file: a library and each other target are
        // separate crates, each under its own crate key.
        let paths = at
            .here
            .iter()
            .filter(|path| module.len() > 1 && !self.roots.contains_key(*path))
            .collect::<Vec<_>>();
        if let (Some(library), false) = (module.first().map(String::as_str), paths.is_empty()) {
            let mut tested = BTreeSet::new();
            let admitted = self.admitted(module, library, &at.declarers, &paths, &mut tested);
            for path in paths {
                let Some((left_out, normal_only, keys)) = results.get_mut(path) else {
                    continue;
                };
                let Some(mut reached) = admitted.get(path).cloned() else {
                    *left_out = true;
                    continue;
                };
                *normal_only = !reached.is_empty() && !tested.contains(path.as_str());
                if reached.contains(library) {
                    reached.remove(&super::test_build::test_key(library));
                }
                if reached.iter().any(|key| key != library) {
                    let own = reached.take(library);
                    *keys = Some(own.into_iter().chain(reached).collect());
                }
            }
        }
        for (path, (left_out, normal_only, keys)) in results {
            self.settle(path, left_out, normal_only, keys, pending);
        }
    }

    /// The crate keys that select each of `paths`, the files at the module path `module`.
    /// A file that no key selects among several is missing.
    fn admitted<'paths>(
        &self,
        module: &[String],
        library: &str,
        declarers: &BTreeSet<ProjectPath>,
        paths: &[&'paths ProjectPath],
        tested: &mut BTreeSet<String>,
    ) -> BTreeMap<&'paths ProjectPath, BTreeSet<String>> {
        // Each crate key reaching this module, with the files its `mod` items select.
        let mut selections = BTreeMap::<String, Option<BTreeSet<&str>>>::new();
        for declarer in declarers {
            let Some(stated) = self.files.get(declarer) else {
                continue;
            };
            let reached = self
                .keys
                .get(declarer)
                .filter(|_| !self.left_out.contains(declarer))
                .map_or_else(|| vec![library.to_owned()], Clone::clone);
            for item in stated.items.iter().filter(|item| item.module == module) {
                let selected = item.file.among(paths);
                if item.active.test != Some(false) && !self.normal_only.contains(declarer) {
                    if let Some(selected) = selected {
                        tested.insert(selected.to_owned());
                    } else {
                        tested.extend(paths.iter().map(|path| path.as_str().to_owned()));
                    }
                }
                if self.normal_only.contains(declarer) && item.active.test_only() {
                    continue;
                }
                for key in reached.iter().filter_map(|key| item.key_in(key)) {
                    let selection = selections
                        .entry(key)
                        .or_insert_with(|| Some(BTreeSet::new()));
                    match (selection.as_mut(), selected) {
                        (Some(files), Some(path)) => {
                            files.insert(path);
                        }
                        _ => *selection = None,
                    }
                }
            }
        }
        let mut admitted = BTreeMap::<_, BTreeSet<String>>::new();
        if let &[path] = paths
            && (!selections.is_empty() || declarers.is_empty())
        {
            // A sole physical file needs no choice to be admitted. A crate can
            // still select a projection of a different file at this module path.
            admitted.insert(path, BTreeSet::new());
        }
        for (key, selection) in selections {
            let files = selection.unwrap_or_default();
            let mut chosen = paths.iter().filter(|path| files.contains(path.as_str()));
            if let (Some(&path), None) = (chosen.next(), chosen.next()) {
                admitted.entry(path).or_default().insert(key);
            }
        }
        admitted
    }

    /// Whether a conditional chain that is not known to be admitted declares the file at
    /// `path` as the module `module`.
    fn only_chained(&self, path: &ProjectPath, module: &[String]) -> bool {
        let Some((last, outer)) = module.split_last() else {
            return false;
        };
        self.chains.get(path.as_str()).is_some_and(|parents| {
            parents.iter().any(|(parent, name)| {
                name == last
                    && self
                        .files
                        .get(parent)
                        .is_none_or(|parent| parent.base.is_empty() || parent.base == outer)
            })
        })
    }

    /// Keeps the result of one file. The modules its `mod` items name follow it when it
    /// differs from the held one.
    fn settle(
        &mut self,
        path: &ProjectPath,
        left_out: bool,
        normal_only: bool,
        keys: Option<Vec<String>>,
        pending: &mut Pending,
    ) {
        let was_left_out = self.left_out.contains(path);
        let was_normal = self.normal_only.contains(path);
        if was_normal == normal_only
            && was_left_out == left_out
            && self.keys.get(path) == keys.as_ref()
        {
            return;
        }
        edit(&mut self.left_out, path.clone(), left_out);
        edit(&mut self.normal_only, path.clone(), normal_only);
        let earlier = match keys {
            Some(keys) => self.keys.insert(path.clone(), keys),
            None => self.keys.remove(path),
        };
        let earlier = (was_left_out, was_normal, earlier);
        pending.files.entry(path.clone()).or_insert(earlier);
        if let Some(stated) = self.files.get(path) {
            for item in &stated.items {
                if item.module.len() > stated.base.len() {
                    note(pending, &item.module);
                }
            }
        }
    }

    /// The bytes a publication is charged for this selection.
    pub(in crate::static_resolution) const fn bytes(&self) -> usize {
        self.bytes
    }

    pub(in crate::static_resolution) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
    ) -> (usize, T) {
        let (files, tracker) = self.files.retained_size(tracker, |path, stated, tracker| {
            let (path, tracker) = path.get_heap_size_with_tracker(tracker);
            let (stated, tracker) = retained_arc_material(stated, tracker, |held, tracker| {
                (held.heap_bytes(), tracker)
            });
            (path.saturating_add(stated), tracker)
        });
        let (modules, tracker) = self
            .modules
            .retained_size(tracker, |path, module, tracker| {
                let (module, tracker) = retained_arc_material(module, tracker, |held, tracker| {
                    let paths = held.here.len().saturating_add(held.declarers.len());
                    (paths.saturating_mul(size_of::<ProjectPath>()), tracker)
                });
                (path_bytes(path).saturating_add(module), tracker)
            });
        let (chains, tracker) = self
            .chains
            .retained_size(tracker, |place, parents, tracker| {
                let (parents, tracker) =
                    retained_arc_material(parents, tracker, |held, tracker| {
                        let rows = held
                            .len()
                            .saturating_mul(size_of::<(ProjectPath, String)>());
                        (rows, tracker)
                    });
                (place.len().saturating_add(parents), tracker)
            });
        let keys = self
            .keys
            .values()
            .chain(self.roots.values())
            .map(|keys| path_bytes(keys))
            .fold(0, usize::saturating_add);
        (
            files
                .saturating_add(modules)
                .saturating_add(chains)
                .saturating_add(
                    self.normal_only
                        .len()
                        .saturating_mul(size_of::<ProjectPath>()),
                )
                .saturating_add(keys),
            tracker,
        )
    }
}

/// Puts `row` into `rows`, or takes it out.
fn edit<R: Ord>(rows: &mut BTreeSet<R>, row: R, present: bool) {
    if present {
        rows.insert(row);
    } else {
        rows.remove(&row);
    }
}

fn note(pending: &mut Pending, module: &[String]) {
    if !module.is_empty() {
        pending.modules.insert((module.len(), module.to_vec()));
    }
}
