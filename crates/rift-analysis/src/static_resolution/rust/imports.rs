//! The names `use` items give in their modules, kept by file and by path.
//!
//! Which name a `use` item gives follows from its file, from the module paths of that file,
//! and from whether the head of its path names an item of the module or a dependency. So
//! each file has a step of its own ([`super::file_steps`]), and after an edit only the
//! exports of the files whose steps ran again are replaced.

use std::collections::BTreeSet;
use std::sync::Arc;

use get_size2::{GetSize, GetSizeTracker};
use rift_core::ProjectPath;
use rift_protocol::retained_arc_material;
use rift_syntax::{RustKeyword, RustStdName};

use super::super::replay::askers::Form;
use super::super::replay::changed_rows::ChangedRows;
#[cfg(test)]
use super::super::replay::lookups::written_out;
use super::super::replay::lookups::{Answering, Key, record_row};
use super::file_steps::FileSteps;
use super::returns::Opening;
use super::sorted_map::SortedMap;
use super::stated_rows::{PathKey, address, always_listed};
use super::{
    Binding, Cell, File, Namespaces, PriorTables, Row, TableName, Work, is_type_binding, path_cells,
};

/// The exports and globs of every file, with what their steps asked. One publication hands
/// them to the next, and the copy shares what no edit concerns.
#[derive(Clone, Debug, Default)]
pub(in crate::static_resolution) struct Imports {
    files: SortedMap<ProjectPath, Arc<FileImports>>,
    named: SortedMap<PathKey, Exports>,
    steps: FileSteps,
    /// The work of all steps, those of earlier publications included.
    used: usize,
    bytes: usize,
}

/// What the `use` items of one file give.
#[derive(Debug, PartialEq, Eq)]
struct FileImports {
    /// The exports by the paths they give, in the order of the file.
    exports: Box<[(PathKey, Arc<Export>)]>,
    /// The globs by their places among the `use` paths. Only a pass that reads the file
    /// looks them up.
    globs: Box<[usize]>,
    /// The work of the step.
    used: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Export {
    pub(super) module: Vec<String>,
    pub(super) target: Vec<String>,
    pub(super) visibility: Option<String>,
    pub(super) file: ProjectPath,
    /// The place of the path among the `use` paths of the file, which stays when an edit
    /// moves the path.
    pub(super) place: usize,
}

/// The exports that give one path.
#[derive(Clone, Debug)]
pub(super) enum Exports {
    One(Arc<Export>),
    Several(Arc<[Arc<Export>]>),
}

impl Exports {
    fn of(mut exports: Vec<Arc<Export>>) -> Option<Self> {
        match exports.len() {
            0 => None,
            1 => exports.pop().map(Self::One),
            _ => Some(Self::Several(exports.into())),
        }
    }

    pub(super) fn as_slice(&self) -> &[Arc<Export>] {
        match self {
            Self::One(export) => std::slice::from_ref(export),
            Self::Several(exports) => exports,
        }
    }

    /// The export that gives the path; `None` when several do.
    pub(super) fn one(&self) -> Option<&Export> {
        match self {
            Self::One(export) => Some(export),
            Self::Several(_) => None,
        }
    }

    fn heap_bytes(&self) -> usize {
        match self {
            Self::One(_) => 0,
            Self::Several(exports) => size_of_val(exports.as_ref()),
        }
    }
}

/// The place is left out: a pass reads it only after it looked up `file` in the source
/// files.
impl Row for Export {
    fn cells(&self, cells: &mut Vec<Cell>) {
        path_cells(&self.module, cells);
        path_cells(&self.target, cells);
        cells.push(self.visibility.as_deref().map_or(Cell::Nothing, Cell::text));
        cells.push(Cell::text(self.file.as_str()));
    }
}

impl Row for Exports {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.push(Cell::Count(self.as_slice().len()));
        for export in self.as_slice() {
            export.cells(cells);
        }
    }
}

/// The imports of a publication, and how they were prepared.
pub(super) struct PreparedImports {
    pub(super) imports: Arc<Imports>,
    /// How many files had their `use` items read, or are gone.
    pub(super) ran: usize,
    /// The paths whose rows can differ from those of the earlier publication; `None` when
    /// any can.
    pub(super) reached: Option<BTreeSet<PathKey>>,
}

/// The tables the steps read: those the files state, and the root of each crate, which
/// every lookup of a module path asks for.
fn read_forms() -> BTreeSet<Form> {
    let mut forms = always_listed();
    forms.insert(TableName::CrateRoots.into());
    forms
}

impl Imports {
    /// The imports of the files of `namespaces`: those of the earlier publication, where
    /// there are some, but for the files an edit concerns. `opening` opens a file as each
    /// other crate reads it. `steps` tells whether the next publication gets the imports,
    /// and whether a file pass asked for the tables.
    ///
    /// An edit in a function body leaves the `use` items of the file as they are.
    pub(super) fn prepare<'source>(
        namespaces: &Namespaces<'source>,
        tables: &PriorTables<'_>,
        (opening, steps): (&Opening<'_, 'source>, (bool, bool)),
        work: &mut Work,
    ) -> Option<PreparedImports> {
        let listed = read_forms();
        let changed = &namespaces.changed_rows;
        let is_comparable = listed.iter().all(|form| changed.covers(*form));
        let held = tables.imports.filter(|_| is_comparable);
        let (due, gone) = match held {
            Some(held) => {
                let touched = namespaces.touched_files(&tables.changed);
                let due = held.steps.concerned(touched, changed).into_iter();
                due.partition::<Vec<_>, _>(|path| namespaces.is_rust_file(path))
            }
            None => (namespaces.rust_paths(), Vec::new()),
        };
        let ran = due.len().saturating_add(gone.len());
        let mut reached = BTreeSet::new();
        let imports = match held {
            Some(held) if ran == 0 => Arc::clone(held),
            _ => {
                let mut imports = held.map(|held| Self::clone(held)).unwrap_or_default();
                for path in gone {
                    imports.set(&path, None, &mut reached);
                    imports.steps.remove(&path);
                }
                let results = imports.steps.run(&due, steps, |path| {
                    let file = namespaces.source_files.0.get(path)?;
                    FileImports::of_every_crate(namespaces, file, opening)
                });
                for (path, (rows, questions)) in due.iter().zip(results) {
                    imports.set(path, Some(rows?), &mut reached);
                    imports.steps.register(path, questions, &listed);
                }
                Arc::new(imports)
            }
        };
        work.used = work.used.saturating_add(imports.used);
        Some(PreparedImports {
            imports,
            ran,
            reached: held.map(|_| reached),
        })
    }

    /// Sets or takes out what the file at `path` gives. The paths it gave and gives come to
    /// `reached`, unless they are all as they were.
    fn set(
        &mut self,
        path: &ProjectPath,
        rows: Option<FileImports>,
        reached: &mut BTreeSet<PathKey>,
    ) {
        if self.files.get(path).map(Arc::as_ref) == rows.as_ref() {
            return;
        }
        let charge = |rows: &FileImports| (FileImports::bytes_of(path, rows), rows.used);
        let (bytes, used) = rows.as_ref().map_or((0, 0), charge);
        let rows = rows.map(Arc::new);
        let held = match &rows {
            Some(rows) => self.files.insert(path.clone(), Arc::clone(rows)),
            None => self.files.remove(path),
        };
        let before = held.as_deref().map_or((0, 0), charge);
        self.bytes = self.bytes.saturating_sub(before.0).saturating_add(bytes);
        self.used = self.used.saturating_sub(before.1).saturating_add(used);
        for (key, export) in held.iter().flat_map(|rows| &rows.exports) {
            let mut exports = self.exports_at(key);
            exports.retain(|held| !Arc::ptr_eq(held, export));
            self.set_exports(key, exports);
            reached.insert(key.clone());
        }
        for (key, export) in rows.iter().flat_map(|rows| &rows.exports) {
            let mut exports = self.exports_at(key);
            exports.push(Arc::clone(export));
            self.set_exports(key, exports);
            reached.insert(key.clone());
        }
    }

    fn exports_at(&self, key: &PathKey) -> Vec<Arc<Export>> {
        let held = self.named.get(key);
        held.map_or_else(Vec::new, |held| held.as_slice().to_vec())
    }

    fn set_exports(&mut self, key: &PathKey, exports: Vec<Arc<Export>>) {
        match Exports::of(exports) {
            Some(exports) => {
                self.named.insert(key.clone(), exports);
            }
            None => {
                self.named.remove(key);
            }
        }
    }

    /// What gives `path`.
    pub(super) fn at(&self, path: &[String]) -> Option<&Exports> {
        let found = self.named.find(PathKey::order(path));
        record_row(
            TableName::Imports.into(),
            path,
            found.map(address),
            // The row names no declaration.
            |_| {},
        );
        found.map(|(_, exports)| exports)
    }

    /// The globs of the file at `path` by their places among its `use` paths; `None` when it
    /// has none.
    pub(super) fn globs(&self, path: &str) -> Option<&[usize]> {
        let rows = self.files.get(path)?;
        Some(rows.globs.as_ref()).filter(|globs| !globs.is_empty())
    }

    /// Lists the rows that differ from the `earlier` ones, among those `reached` names.
    pub(super) fn list_changes(
        &self,
        earlier: &Self,
        reached: Option<&BTreeSet<PathKey>>,
        changed: &mut ChangedRows,
    ) {
        changed.cover(TableName::Imports);
        let mut state = |key: &PathKey| {
            let before = earlier.named.get(key).map(|row| row as &dyn Row);
            let now = self.named.get(key).map(|row| row as &dyn Row);
            changed.state(TableName::Imports, &key.to_path(), before, now);
        };
        if let Some(reached) = reached {
            reached.iter().for_each(state);
        } else {
            let rows = earlier.named.iter().chain(self.named.iter());
            let keys = rows.map(|(key, _)| key).collect::<BTreeSet<_>>();
            keys.into_iter().for_each(&mut state);
        }
    }

    /// How many files have a step that runs in every publication.
    pub(in crate::static_resolution) fn unlisted(&self) -> usize {
        self.steps.unlisted()
    }

    /// The bytes a publication is charged for the exports and for what the steps asked.
    pub(in crate::static_resolution) const fn bytes(&self) -> usize {
        self.bytes.saturating_add(self.steps.bytes())
    }

    pub(in crate::static_resolution) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
    ) -> (usize, T) {
        let (files, tracker) = self.files.retained_size(tracker, |_, rows, tracker| {
            retained_arc_material(rows, tracker, |rows, tracker| (rows.heap_bytes(), tracker))
        });
        let named = |_: &PathKey, exports: &Exports, tracker| (exports.heap_bytes(), tracker);
        let (named, tracker) = self.named.retained_size(tracker, named);
        let bytes = files
            .saturating_add(named)
            .saturating_add(self.steps.bytes());
        (bytes, tracker)
    }

    /// Every path with what gives it, and every file with globs.
    #[cfg(test)]
    pub(super) fn every_import(&self) -> impl PartialEq + std::fmt::Debug + use<> {
        let named = self.named.iter().map(|(key, exports)| {
            let export = exports.one();
            let export = export.map(|export| (written_out(export), export.place));
            (key.to_path(), export)
        });
        let globs = self.files.iter().filter(|(_, rows)| !rows.globs.is_empty());
        let globs = globs.map(|(path, rows)| (path.clone(), rows.globs.clone()));
        (named.collect::<Vec<_>>(), globs.collect::<Vec<_>>())
    }
}

impl Answering for Imports {
    fn row_at<'row>(&'row self, key: &'row Key) -> Option<&'row dyn Row> {
        let Key::Path(path) = key else {
            return None;
        };
        let found = self.named.find(PathKey::order(path));
        found.map(|(_, exports)| exports as &dyn Row)
    }

    fn below(&self, prefix: &[String]) -> bool {
        let first = self.named.first_from(PathKey::order(prefix));
        first.is_some_and(|(key, _)| key.starts_with(prefix))
    }

    fn every_row(&self) -> Vec<Cell> {
        let mut cells = vec![Cell::Count(self.named.iter().count())];
        for (_, exports) in self.named.iter() {
            exports.cells(&mut cells);
        }
        cells
    }
}

impl FileImports {
    /// What the `use` items of `file` give in each crate that compiles it, at each module
    /// path the file has.
    fn of_every_crate<'source>(
        namespaces: &Namespaces<'source>,
        file: &File<'source>,
        opening: &Opening<'_, 'source>,
    ) -> Option<Self> {
        let mut rows = Self::of(namespaces, file)?;
        if file.facts.rust_uses().is_empty() {
            return Some(rows);
        }
        let mut work = Work::new();
        let mut exports = rows.exports.into_vec();
        for other in opening.others(namespaces, file, &mut work) {
            let given = Self::of(namespaces, &other)?;
            exports.extend(given.exports);
            rows.used = rows.used.saturating_add(given.used);
        }
        rows.exports = exports.into();
        rows.used = rows.used.saturating_add(work.used);
        Some(rows)
    }

    fn external<'source>(
        namespaces: &Namespaces<'source>,
        file: &File<'source>,
        module: &[String],
        position: u64,
        parts: &[&str],
        work: &mut Work,
    ) -> bool {
        // A first segment naming no item of the module starts at a dependency
        // crate, as `std`, `core` and `alloc` do (the extern prelude).
        parts.first().is_some_and(|head| {
            matches!(
                *head,
                RustStdName::STD | RustStdName::CORE | RustStdName::ALLOC
            ) || (!(RustKeyword::Crate.matches(head)
                || RustKeyword::SelfValue.matches(head)
                || RustKeyword::Super.matches(head))
                && parts.len() > 1
                && {
                    let mut local = module.to_vec();
                    local.push((*head).to_owned());
                    !namespaces.has_item(TableName::Types, &local)
                        && !namespaces.has_item(TableName::Values, &local)
                        && matches!(
                            file.binding(head, position, is_type_binding, work),
                            Binding::Missing
                        )
                })
        })
    }

    /// What the `use` items of `file` give in the crate it is read in.
    fn of<'source>(namespaces: &Namespaces<'source>, file: &File<'source>) -> Option<Self> {
        let work = &mut Work::new();
        let mut exports = Vec::new();
        let mut globs = Vec::new();
        work.charge();
        for (place, imported) in file.facts.rust_uses().iter().enumerate() {
            work.charge();
            if file.conditional(imported.range) {
                continue;
            }
            if imported.glob {
                globs.push(place);
                continue;
            }
            let Some(module) = namespaces
                .module(file, imported.range.start, work)
                .map(<[String]>::to_vec)
            else {
                continue;
            };
            let namespace = namespaces.file_module_paths(file)?;
            let scope = namespace
                .inline
                .iter()
                .find(|inline| super::test_build::same_module(&inline.path, &module))
                .map(|inline| inline.body)
                .map_or(
                    rift_syntax::ScopeRange::File,
                    rift_syntax::ScopeRange::Inner,
                );
            if imported.scope != scope {
                continue;
            }
            let Some(binding) = file.rust_imports().binding(imported.range) else {
                continue;
            };
            let mut path = module.clone();
            path.push(file.text(binding.name)?.to_owned());
            let Some(parts) = file.use_parts(imported.range, work) else {
                // A use path outside the resolver stays unresolved for this site.
                continue;
            };
            let parts = parts.iter().map(String::as_str).collect::<Vec<_>>();
            let external = Self::external(
                namespaces,
                file,
                &module,
                imported.range.start,
                &parts,
                work,
            );
            let target = if external {
                parts.iter().map(|part| (*part).to_owned()).collect()
            } else {
                let Some(target) =
                    namespaces.absolute_path(file, imported.range.start, &parts, work)
                else {
                    continue;
                };
                target
            };
            let visibility = imported
                .visibility
                .and_then(|range| file.text(range))
                .map(str::to_owned);
            let export = Export {
                module,
                target,
                visibility,
                file: file.document.path.clone(),
                place,
            };
            if matches!(
                file.document.placement.origin().location(),
                Some(rift_core::SourceLocation::Project { .. })
            ) && path
                .first()
                .is_some_and(|name| !super::test_build::is_test(name))
                && file.rust_admission(imported.range.start).test == Some(true)
            {
                let mut key = path.clone();
                let mut test = export.clone();
                super::test_build::in_test(&mut key);
                super::test_build::in_test(&mut test.module);
                if !external {
                    super::test_build::in_test(&mut test.target);
                }
                exports.push((PathKey::new(&key), Arc::new(test)));
            }
            exports.push((PathKey::new(&path), Arc::new(export)));
        }
        Some(Self {
            exports: exports.into(),
            globs: globs.into(),
            used: work.used,
        })
    }

    /// The bytes of what the file at `path` gives, with its places in the two maps.
    fn bytes_of(path: &ProjectPath, rows: &Self) -> usize {
        // Several exports of one path also have a place in a list.
        let named = size_of::<(PathKey, Exports)>().saturating_add(size_of::<Arc<Export>>());
        size_of::<(ProjectPath, Arc<Self>)>()
            .saturating_add(size_of::<Self>())
            .saturating_add(path.as_str().len())
            .saturating_add(named.saturating_mul(rows.exports.len()))
            .saturating_add(rows.heap_bytes())
    }

    fn heap_bytes(&self) -> usize {
        let exports = self.exports.iter().map(|(key, export)| {
            size_of::<(PathKey, Arc<Export>)>()
                .saturating_add(key.bytes())
                .saturating_add(size_of::<Export>())
                .saturating_add(export.heap_bytes())
        });
        exports.fold(size_of_val(self.globs.as_ref()), usize::saturating_add)
    }
}

impl Export {
    fn heap_bytes(&self) -> usize {
        let paths = self
            .module
            .get_heap_size()
            .saturating_add(self.target.get_heap_size());
        paths
            .saturating_add(self.visibility.get_heap_size())
            .saturating_add(self.file.get_heap_size())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(file: &ProjectPath, exports: &[(usize, usize)], globs: &[usize]) -> FileImports {
        let exports = exports.iter().map(|(name, target)| {
            let segments = |name: String| vec!["crate".to_owned(), name];
            let export = Export {
                module: segments("m".to_owned()),
                target: segments(format!("T{target}")),
                visibility: None,
                file: file.clone(),
                place: *name,
            };
            let key = PathKey::new(&segments(format!("N{name}")));
            (key, Arc::new(export))
        });
        FileImports {
            exports: exports.collect(),
            globs: globs.into(),
            used: globs.len().saturating_add(1),
        }
    }

    /// Files give, share and take back a few names in a drawn order. After each step the
    /// rows equal those of a build from nothing, the list of changes names what differs,
    /// and the copy before the step keeps its rows.
    #[test]
    fn edits_equal_a_build_from_nothing() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut draw = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % 1_000_003).expect("a small number") % bound
        };
        let paths = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"]
            .map(|path| ProjectPath::new(path).expect("a path"));
        let mut chosen = [const { None::<(Vec<(usize, usize)>, Vec<usize>)> }; 5];
        let mut imports = Imports::default();
        for step in 0..2_000 {
            let at = draw(paths.len());
            chosen[at] = (draw(5) > 0).then(|| {
                let exports = (0..draw(5)).map(|_| (draw(8), draw(3))).collect();
                (exports, (0..draw(3)).collect())
            });
            let text = |at: usize| {
                let (exports, globs) = chosen[at].as_ref()?;
                Some(rows(&paths[at], exports, globs))
            };
            let earlier = imports.clone();
            let before = earlier.every_import();
            let mut reached = BTreeSet::new();
            imports.set(&paths[at], text(at), &mut reached);

            let mut fresh = Imports::default();
            for (at, path) in paths.iter().enumerate() {
                fresh.set(path, text(at), &mut BTreeSet::new());
            }
            assert_eq!(imports.every_import(), fresh.every_import(), "step {step}");
            assert_eq!(
                (imports.bytes(), imports.used),
                (fresh.bytes(), fresh.used),
                "step {step}"
            );
            assert_eq!(earlier.every_import(), before, "step {step}");
            let changes = |reached| {
                let mut changed = ChangedRows::default();
                imports.list_changes(&earlier, reached, &mut changed);
                let rows = changed.of(TableName::Imports).collect::<Vec<_>>();
                format!("{rows:?}")
            };
            assert_eq!(changes(Some(&reached)), changes(None), "step {step}");
        }
    }
}
