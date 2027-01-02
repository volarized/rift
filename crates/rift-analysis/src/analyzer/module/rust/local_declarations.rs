//! The declarations of the captured library modules that a re-export can name.
//!
//! A declaration stands below the module of its file unless an implementation moved it to
//! its type, so the modules above a path name the files that can declare it. Only those
//! files are read, and what each one declares is held from one publication to the next.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::SymbolKind;
use rift_syntax::{RustKeyword, RustSymbolKind, SyntaxSymbol};

use super::Modules;
use super::file_rows::{FileAnchors, FileRows, SEPARATOR, path_key, prefixes, strings};
use crate::analyzer::module::{Anchors, SelectedFile};

/// One admitted declaration: its file, its syntax facts, and its identity.
pub(super) type LocalDeclaration<'input> = (
    &'input SelectedFile<'input>,
    &'input SyntaxSymbol,
    &'input SymbolAddress,
);

/// Rust imports bind independently in the type, value and macro namespaces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Bindings(u8);

impl Bindings {
    const TYPE: Self = Self(1);
    const VALUE: Self = Self(2);
    const MACRO: Self = Self(4);
    const CONSTRUCTOR: Self = Self(Self::TYPE.0 | Self::VALUE.0);
    pub(super) const ALL: Self = Self(Self::CONSTRUCTOR.0 | Self::MACRO.0);

    pub(super) fn of(symbol: &SyntaxSymbol, source: &str) -> Self {
        if RustSymbolKind::Macro.matches(symbol.kind) {
            Self::MACRO
        } else if RustSymbolKind::Variant.matches(symbol.kind)
            || (RustSymbolKind::Struct.matches(symbol.kind)
                && symbol.body_range.is_none_or(|body| {
                    super::macros::text_range(source, body).is_some_and(|s| s.starts_with('('))
                }))
        {
            // A unit or tuple struct also declares a value constructor.
            Self::CONSTRUCTOR
        } else if symbol.kinds.contains(&SymbolKind::Type)
            || RustSymbolKind::Module.matches(symbol.kind)
        {
            Self::TYPE
        } else {
            Self::VALUE
        }
    }

    pub(super) fn insert(&mut self, other: Self) -> bool {
        if other.0 == 0 || self.0 & other.0 != 0 {
            return false;
        }
        self.0 |= other.0;
        true
    }

    /// Use the same suffixes as the declarations sharing a path in `namespaces`.
    pub(super) fn separate(self, identity: &SymbolAddress) -> Option<SymbolAddress> {
        let namespace = match self {
            Self::VALUE => "value",
            Self::TYPE | Self::CONSTRUCTOR => "type",
            Self::MACRO => "macro",
            _ => return None,
        };
        let path = identity.path();
        let mut members = path.declarations().to_vec();
        let name = members.last_mut()?;
        name.push('@');
        name.push_str(namespace);
        identity.with_path(&path.with_declarations(members)).ok()
    }
}

/// A module at `crate/name` can hide the type from a glob without occupying
/// the item address `crate#name`.
#[derive(Default)]
pub(super) struct LocalBindings {
    pub(super) items: Bindings,
    module: bool,
}

impl LocalBindings {
    /// A glob brings the type and value of a constructor into scope independently.
    pub(super) fn claim(&mut self, mut names: Bindings, glob: bool) -> Option<Bindings> {
        if glob && names == Bindings::CONSTRUCTOR {
            names.0 &= !self.items.0;
        }
        if glob && self.module {
            names.0 &= !Bindings::TYPE.0;
        }
        self.items.insert(names).then_some(names)
    }
}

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
    /// Identities that can shadow an import in this build, including generated items.
    identities: BTreeMap<SymbolAddress, Bindings>,
}

impl ExportedRows {
    fn read(file: &SelectedFile<'_>, anchors: &FileAnchors, modules: &Modules<'_, '_>) -> Self {
        let mut rows = Self {
            anchors: Arc::clone(anchors),
            admission: modules.reached(file.path.as_str()),
            read: 0,
            by_path: BTreeMap::new(),
            identities: BTreeMap::new(),
        };
        if rows.admission.admitted() == Some(false) {
            return rows;
        }
        let mut inactive = BTreeSet::new();
        for (index, symbol) in file.syntax.symbols().iter().enumerate() {
            if RustSymbolKind::Impl.matches(symbol.kind) || symbol.is_rust_local_binding() {
                continue;
            }
            rows.read += 1;
            let Some(identity) = anchors.get(&symbol.qualified_name) else {
                continue;
            };
            if modules.item(file, symbol) == Some(false) {
                inactive.insert(identity);
                continue;
            }
            rows.by_path
                .entry(path_key(&identity.qualified_path()))
                .or_default()
                .push(index);
            rows.identities.entry(identity.clone()).or_default().0 |=
                Bindings::of(symbol, file.source).0;
        }
        // Generated items can have anchors without a syntax row. A name with
        // several physical declarations stays claimed if any one was admitted.
        for identity in anchors.values() {
            if !inactive.contains(identity) && !rows.identities.contains_key(identity) {
                rows.identities.insert(identity.clone(), Bindings::ALL);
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
            .saturating_add(self.identities.len() * size_of::<(SymbolAddress, Bindings)>())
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
        *work = work.checked_add(read)?;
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

    /// One target per namespace. Two declarations in the same namespace
    /// leave the path ambiguous, as does a constructor beside a value.
    pub(super) fn named(
        &mut self,
        path: &[String],
        work: &mut usize,
    ) -> Option<Vec<LocalDeclaration<'input>>> {
        let key = path_key(path);
        let mut names = Bindings::default();
        let mut found = Vec::new();
        for index in self.files_at(&key, work)? {
            let rows = self.rows_of(index, work)?;
            let declaring = &self.files[index];
            let file = declaring.file;
            for &ordinal in rows.by_path.get(&key).into_iter().flatten() {
                let symbol = &file.syntax.symbols()[ordinal];
                if !names.insert(Bindings::of(symbol, file.source)) {
                    return None;
                }
                let identity = declaring.anchors.get(&symbol.qualified_name)?;
                found.push((file, symbol, identity));
            }
        }
        Some(found)
    }

    /// Names occupied by the declarations at one address, across its placements.
    pub(super) fn bindings(
        &mut self,
        identity: &SymbolAddress,
        work: &mut usize,
    ) -> Option<LocalBindings> {
        let mut names = LocalBindings::default();
        let key = path_key(&identity.qualified_path());
        for index in self.files_at(&key, work)? {
            let rows = self.rows_of(index, work)?;
            if let Some(held) = rows.identities.get(identity) {
                names.items.0 |= held.0;
            }
            if !names.module
                && let Some(symbols) = rows.by_path.get(&key)
            {
                let file = self.files[index].file;
                if symbols
                    .iter()
                    .any(|&i| RustSymbolKind::Module.matches(file.syntax.symbols()[i].kind))
                {
                    names.module = true;
                }
            }
        }
        Some(names)
    }

    pub(super) fn declares(&mut self, identity: &SymbolAddress, work: &mut usize) -> Option<bool> {
        Some(self.bindings(identity, work)?.items != Bindings::default())
    }

    /// Direct members of `module` visible to the glob in `importer`. An invisible
    /// member cannot compete with another glob, even before its target resolves.
    pub(super) fn members(
        &mut self,
        module: &[String],
        importer: &[String],
        work: &mut usize,
        scratch: &mut crate::resolution_budget::Scratch,
    ) -> Option<BTreeSet<String>> {
        let target = path_key(module);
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
            let file = self.files[index].file;
            for (key, symbols) in rows.by_path.range(below.clone()..) {
                read += 1;
                if !key.starts_with(&below) {
                    break;
                }
                if let Some(name) = member(key)
                    && symbols.iter().any(|&i| {
                        let visibility = file.syntax.symbols()[i].visibility.as_deref();
                        match visibility {
                            Some(RustKeyword::PUB) => true,
                            None | Some(RustKeyword::PRIVATE) => importer.starts_with(module),
                            _ => super::visible_within(visibility, module)
                                .is_none_or(|scope| importer.starts_with(&scope)),
                        }
                    })
                {
                    scratch.reserve(
                        3 * size_of::<String>() + name.len(),
                        file.path.as_str(),
                        &name,
                    )?;
                    members.insert(name);
                }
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
