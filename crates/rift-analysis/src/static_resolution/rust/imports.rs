//! Rust import tables resolved against a complete captured namespace.

use rift_syntax::ShippedLanguage;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use get_size2::{GetSize, GetSizeTracker};
use rift_core::ProjectPath;
use rift_protocol::{retained_arc_material, retained_map_material};
use rift_syntax::{RustKeyword, RustStdName};

use super::{
    Binding, Cell, File, Namespaces, Row, Table, TableName, Work, insert, is_type_binding,
    path_cells,
};

#[derive(Debug)]
pub(in crate::static_resolution) struct Imports {
    pub(super) named: Table<Vec<String>, Option<Export>>,
    /// The globs of each file by their places among its `use` paths. Only a pass that
    /// reads the file looks them up.
    pub(super) globs: BTreeMap<ProjectPath, Vec<usize>>,
    used: usize,
    complete: bool,
    bytes: OnceLock<usize>,
}

impl Default for Imports {
    fn default() -> Self {
        Self {
            named: Table::new(TableName::Imports),
            globs: BTreeMap::new(),
            used: 0,
            complete: false,
            bytes: OnceLock::new(),
        }
    }
}

#[derive(Debug)]
pub(super) struct Export {
    pub(super) module: Vec<String>,
    pub(super) target: Vec<String>,
    pub(super) visibility: Option<String>,
    pub(super) file: ProjectPath,
    /// The place of the path among the `use` paths of the file, which stays when an edit
    /// moves the path.
    pub(super) place: usize,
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

    fn files(&self, state: &mut dyn FnMut(&str)) {
        state(self.file.as_str());
    }
}

impl Imports {
    pub(super) fn prepare<'source>(
        namespaces: &Namespaces<'source>,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
        previous: Option<&Arc<Self>>,
    ) -> Option<(Arc<Self>, bool)> {
        let before = work.used;
        if let Some(previous) = previous.filter(|previous| previous.complete) {
            work.used = work.used.saturating_add(previous.used);
            return Some((Arc::clone(previous), true));
        }
        let mut imports = Self::default();
        imports.index_exports(namespaces, files, work)?;
        imports.complete = true;
        imports.used = work.used.saturating_sub(before);
        Some((Arc::new(imports), false))
    }

    pub(in crate::static_resolution) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
    ) -> (usize, T) {
        let (named, tracker) = retained_map_material(
            self.named.prepared_rows(),
            tracker,
            |entry, tracker| match entry {
                Some(entry) => entry.retained_size(tracker),
                None => (0, tracker),
            },
        );
        let (globs, tracker) = retained_map_material(&self.globs, tracker, |entries, tracker| {
            (
                entries
                    .capacity()
                    .saturating_mul(std::mem::size_of::<usize>()),
                tracker,
            )
        });
        (named.saturating_add(globs), tracker)
    }

    pub(in crate::static_resolution) fn measured_size(self: &Arc<Self>) -> Option<usize> {
        (self.complete && self.used > 0).then(|| {
            *self.bytes.get_or_init(|| {
                retained_arc_material(self, get_size2::StandardTracker::new(), Self::retained_size)
                    .0
            })
        })
    }

    fn index_exports<'source>(
        &mut self,
        namespaces: &Namespaces<'source>,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
    ) -> Option<()> {
        for file in files
            .values()
            .filter(|file| file.language == Some(ShippedLanguage::Rust))
        {
            work.charge();
            for (place, imported) in file.facts.rust_uses().iter().enumerate() {
                work.charge();
                if file.conditional(imported.range) {
                    continue;
                }
                if imported.glob {
                    self.globs
                        .entry(file.document.path.clone())
                        .or_default()
                        .push(place);
                    continue;
                }
                let Some(module) = namespaces
                    .module(file, imported.range.start, work)
                    .map(<[String]>::to_vec)
                else {
                    continue;
                };
                let namespace = namespaces.own_modules(file.document.path.as_str())?;
                let scope = namespace
                    .inline
                    .iter()
                    .find(|inline| inline.path == module)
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
                // A first segment naming no item of the module starts at a dependency
                // crate, as `std`, `core` and `alloc` do (the extern prelude).
                let external = parts.first().is_some_and(|head| {
                    matches!(
                        *head,
                        RustStdName::STD | RustStdName::CORE | RustStdName::ALLOC
                    ) || (!(RustKeyword::Crate.matches(head)
                        || RustKeyword::SelfValue.matches(head)
                        || RustKeyword::Super.matches(head))
                        && parts.len() > 1
                        && {
                            let mut local = module.clone();
                            local.push((*head).to_owned());
                            !namespaces.has_item(TableName::Types, &local)
                                && !namespaces.has_item(TableName::Values, &local)
                                && matches!(
                                    file.binding(head, imported.range.start, is_type_binding, work),
                                    Binding::Missing
                                )
                        })
                });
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
                insert(
                    &mut self.named,
                    path,
                    Export {
                        module,
                        target,
                        visibility,
                        file: file.document.path.clone(),
                        place,
                    },
                );
            }
        }
        Some(())
    }
}

impl Export {
    fn retained_size<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (module, tracker) = self.module.get_heap_size_with_tracker(tracker);
        let (target, tracker) = self.target.get_heap_size_with_tracker(tracker);
        let (visibility, tracker) = self.visibility.get_heap_size_with_tracker(tracker);
        let (file, tracker) = self.file.get_heap_size_with_tracker(tracker);
        (
            module
                .saturating_add(target)
                .saturating_add(visibility)
                .saturating_add(file),
            tracker,
        )
    }
}
