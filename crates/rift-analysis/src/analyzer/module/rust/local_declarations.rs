//! The declarations of the captured library modules that a re-export can name.
//!
//! A declaration stands below the module of its file unless an implementation moved it to
//! its type, so the modules above a path name the files that can declare it. Only those
//! files are read, and what each one declares is held from one publication to the next.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_protocol::identity::SymbolAddress;
use rift_syntax::{RustSymbolKind, SyntaxSymbol};

use super::Modules;
use super::file_rows::{FileAnchors, FileRows, SEPARATOR, path_key, prefixes, strings};
use crate::analyzer::module::{Anchors, SelectedFile};

/// One admitted declaration: its file, its syntax facts, and its identity.
pub(super) type LocalDeclaration<'input> = (
    &'input SelectedFile<'input>,
    &'input SyntaxSymbol,
    &'input SymbolAddress,
);

/// What one file declares for the re-exports of its crate.
#[derive(Debug)]
pub(super) struct ExportedRows {
    /// The declarations and the module admission these rows were read with.
    anchors: FileAnchors,
    admission: super::configuration::Admission,
    /// The declarations read, implementations and local bindings aside.
    read: usize,
    /// The rows of the declarations at each path that are not known to be inactive.
    by_path: BTreeMap<String, Vec<usize>>,
    /// Every established identity, for local-name checks.
    identities: BTreeSet<SymbolAddress>,
}

impl ExportedRows {
    fn read(file: &SelectedFile<'_>, anchors: &FileAnchors, modules: &Modules<'_, '_>) -> Self {
        let mut rows = Self {
            anchors: Arc::clone(anchors),
            admission: modules.reached(file.path.as_str()),
            read: 0,
            by_path: BTreeMap::new(),
            identities: anchors.values().cloned().collect(),
        };
        for (index, symbol) in file.syntax.symbols().iter().enumerate() {
            if RustSymbolKind::Impl.matches(symbol.kind) || symbol.is_rust_local_binding() {
                continue;
            }
            rows.read += 1;
            if modules.admitted(file, symbol.item_range) == Some(false) {
                continue;
            }
            if let Some(identity) = anchors.get(&symbol.qualified_name) {
                rows.by_path
                    .entry(path_key(&identity.qualified_path()))
                    .or_default()
                    .push(index);
            }
        }
        rows
    }

    pub(super) fn heap_bytes(&self) -> usize {
        let rows = self
            .by_path
            .values()
            .map(|rows| (rows.len() + 3) * size_of::<usize>());
        rows.fold(strings(self.by_path.keys()), usize::saturating_add)
            .saturating_add(self.identities.len() * size_of::<SymbolAddress>())
    }
}

/// A file of the captured modules, with its rows once a lookup read them.
struct DeclaringFile<'input> {
    file: &'input SelectedFile<'input>,
    anchors: &'input FileAnchors,
    rows: Option<Arc<ExportedRows>>,
}

/// The declarations of the captured modules, read file by file as lookups ask for them.
pub(super) struct LocalDeclarations<'input, 'walk, 'held> {
    files: Vec<DeclaringFile<'input>>,
    /// The files of each module.
    modules: BTreeMap<String, Vec<usize>>,
    /// The files with a declaration at a path outside their module.
    moved: BTreeMap<String, Vec<usize>>,
    admission: &'walk Modules<'walk, 'walk>,
    rows: &'walk mut FileRows<'held>,
}

impl<'input, 'walk, 'held> LocalDeclarations<'input, 'walk, 'held> {
    #[rift_tracing::timed("analysis.rust_list_declarations", component = "analysis")]
    pub(super) fn new(
        selected: &'input [SelectedFile<'input>],
        (anchors, assigned, shared): (
            &'input Anchors,
            &super::AssignedModules,
            &'input BTreeMap<String, Vec<super::SharedRustModule>>,
        ),
        admission: &'walk Modules<'walk, 'walk>,
        rows: &'walk mut FileRows<'held>,
    ) -> Self {
        let mut declarations = Self {
            files: Vec::new(),
            modules: BTreeMap::new(),
            moved: BTreeMap::new(),
            admission,
            rows,
        };
        for file in selected {
            let path = file.path.as_str();
            for placement in shared.get(path).into_iter().flatten() {
                let key = path_key(placement.module().path().module());
                declarations
                    .modules
                    .entry(key)
                    .or_default()
                    .push(declarations.files.len());
                declarations.files.push(DeclaringFile {
                    file,
                    anchors: placement.anchors(),
                    rows: None,
                });
            }
            let Some(anchors) = anchors.get(path) else {
                continue;
            };
            let index = declarations.files.len();
            let module = assigned.get(path).map(|module| path_key(module));
            let moved = declarations
                .rows
                .moved_paths(path, anchors)
                .filter(|_| module.is_some())
                .unwrap_or_else(|| outside(anchors, module.as_deref()));
            for path in moved {
                declarations.moved.entry(path).or_default().push(index);
            }
            if let Some(module) = module {
                declarations.modules.entry(module).or_default().push(index);
            }
            declarations.files.push(DeclaringFile {
                file,
                anchors,
                rows: None,
            });
        }
        declarations
    }

    /// Counts the rows visited, rejecting arithmetic overflow.
    pub(super) fn charge(work: &mut usize, read: usize) -> Option<()> {
        crate::ResolutionBudget::current().ready()?;
        *work = work
            .checked_add(read)
            .or_else(|| crate::ResolutionBudget::current().overrun())?;
        Some(())
    }

    /// What the file at `index` declares, read and counted once.
    fn rows_of(&mut self, index: usize, work: &mut usize) -> Option<Arc<ExportedRows>> {
        let declaring = self.files.get_mut(index)?;
        if let Some(rows) = &declaring.rows {
            return Some(Arc::clone(rows));
        }
        let (file, anchors, modules) = (declaring.file, declaring.anchors, self.admission);
        let path = file.path.as_str();
        let admission = modules.reached(path);
        let rows = self.rows.exported(
            path,
            |held| Arc::ptr_eq(&held.anchors, anchors) && held.admission == admission,
            || ExportedRows::read(file, anchors, modules),
        );
        declaring.rows = Some(Arc::clone(&rows));
        Self::charge(work, rows.read)?;
        Some(rows)
    }

    /// The files that can declare the path `key` names. Counts every file of a module or a
    /// path beside its first one: a walk over the modules above the path is its length.
    fn files_at(&self, key: &str, work: &mut usize) -> Option<BTreeSet<usize>> {
        let mut found = BTreeSet::new();
        let modules = prefixes(key).filter_map(|module| self.modules.get(module));
        for files in modules.chain(self.moved.get(key)) {
            Self::charge(work, files.len().saturating_sub(1))?;
            found.extend(files);
        }
        Some(found)
    }

    /// The one declaration at `path` that is not known to be inactive.
    pub(super) fn only(
        &mut self,
        path: &[String],
        work: &mut usize,
    ) -> Option<LocalDeclaration<'input>> {
        let key = path_key(path);
        let mut found = None;
        for index in self.files_at(&key, work)? {
            let rows = self.rows_of(index, work)?;
            for symbol in rows.by_path.get(&key).into_iter().flatten() {
                if found.replace((index, *symbol)).is_some() {
                    return None;
                }
            }
        }
        let (index, symbol) = found?;
        let declaring = self.files.get(index)?;
        let symbol = declaring.file.syntax.symbols().get(symbol)?;
        let identity = declaring.anchors.get(&symbol.qualified_name)?;
        Some((declaring.file, symbol, identity))
    }

    /// Whether a file of the captured modules declares `identity`; `None` once the
    /// lookups read all they may.
    pub(super) fn declares(&mut self, identity: &SymbolAddress, work: &mut usize) -> Option<bool> {
        for index in self.files_at(&path_key(&identity.qualified_path()), work)? {
            if self.rows_of(index, work)?.identities.contains(identity) {
                return Some(true);
            }
        }
        Some(false)
    }

    /// The names declared directly below the path `target`, sorted.
    pub(super) fn members(
        &mut self,
        target: &[String],
        work: &mut usize,
        scratch: &mut crate::resolution_budget::Scratch,
    ) -> Option<BTreeSet<String>> {
        let target = path_key(target);
        let below = format!("{target}{SEPARATOR}");
        let member = |key: &str| {
            key.strip_prefix(&below)
                .filter(|name| !name.contains(SEPARATOR))
                .map(str::to_owned)
        };
        let mut files = self.files_at(&target, work)?;
        let own = self.modules.get(&target).into_iter().flatten();
        for file in own {
            Self::charge(work, 1)?;
            files.insert(*file);
        }
        let moved = self.moved.range(below.clone()..);
        for (key, moved) in moved.take_while(|(key, _)| key.starts_with(&below)) {
            Self::charge(work, moved.len())?;
            if member(key).is_some() {
                files.extend(moved);
            }
        }
        let mut members = BTreeSet::new();
        for index in files {
            let rows = self.rows_of(index, work)?;
            let mut read = 0;
            for (key, _) in rows.by_path.range(below.clone()..) {
                read += 1;
                if !key.starts_with(&below) {
                    break;
                }
                scratch.take(3 * size_of::<String>() + key.len())?;
                members.extend(member(key));
            }
            Self::charge(work, read)?;
        }
        Some(members)
    }
}

/// The [`path_key`] of each of `anchors` that does not stand below `module`.
fn outside(anchors: &FileAnchors, module: Option<&str>) -> Vec<String> {
    let below = module.map(|module| format!("{module}{SEPARATOR}"));
    anchors
        .values()
        .map(|identity| path_key(&identity.qualified_path()))
        .filter(|key| below.as_ref().is_none_or(|below| !key.starts_with(below)))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}
