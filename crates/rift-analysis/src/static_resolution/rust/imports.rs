//! Rust import and placed alias tables resolved against a complete captured namespace.

use rift_syntax::ShippedLanguage;
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use get_size2::{GetSize, GetSizeTracker};
use rift_core::ProjectPath;
use rift_protocol::read::SymbolKind;
use rift_protocol::{retained_arc_material, retained_map_material};
use rift_syntax::{ByteRange, RustKeyword, RustStdName, RustSymbolKind, StaticBindingKind};

use super::{
    Binding, Cell, File, Namespaces, Row, Table, TableName, Target, Work, insert, is_type_binding,
    path_cells,
};

#[derive(Debug)]
pub(in crate::static_resolution) struct Imports {
    pub(super) named: Table<Vec<String>, Option<Export>>,
    /// The globs of each file, which only a pass that reads the file looks up.
    pub(super) globs: BTreeMap<ProjectPath, Vec<Glob>>,
    aliases: Box<[Alias]>,
    used: usize,
    complete: bool,
    bytes: OnceLock<usize>,
}

impl Default for Imports {
    fn default() -> Self {
        Self {
            named: Table::new(TableName::Imports),
            globs: BTreeMap::new(),
            aliases: Box::default(),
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
    pub(super) written: ByteRange,
}

/// The position in `written` is left out: a pass reads it only after it looked up `file`
/// in the source files.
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

#[derive(Debug)]
pub(super) struct Glob {
    pub(super) range: ByteRange,
    pub(super) scope: rift_syntax::ScopeRange,
}

#[derive(Debug)]
struct Alias {
    path: Vec<String>,
    file: ProjectPath,
    ordinal: usize,
}

impl Imports {
    pub(super) fn prepare<'source>(
        namespaces: &mut Namespaces<'source>,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
        previous: Option<&Arc<Self>>,
    ) -> Option<(Arc<Self>, bool)> {
        let before = work.used;
        if let Some(previous) = previous.filter(|previous| previous.complete)
            && let Some(aliases) = previous.bind_aliases(files)
        {
            work.used = work.used.saturating_add(previous.used);
            Self::apply_aliases(namespaces, aliases);
            return Some((Arc::clone(previous), true));
        }
        let mut imports = Self::default();
        imports.index_exports(namespaces, files, work)?;
        imports.aliases = Self::index_aliases(namespaces, files, work)?;
        Self::apply_aliases(namespaces, imports.bind_aliases(files)?);
        imports.complete = true;
        imports.used = work.used.saturating_sub(before);
        Some((Arc::new(imports), false))
    }

    fn bind_aliases<'source>(
        &self,
        files: &BTreeMap<&'source str, File<'source>>,
    ) -> Option<Vec<(&[String], Target<'source>)>> {
        self.aliases
            .iter()
            .map(|alias| {
                let file = files.get(alias.file.as_str())?.document;
                let symbol = file.facts.symbols().get(alias.ordinal)?;
                Some((alias.path.as_slice(), Target { file, symbol }))
            })
            .collect()
    }

    fn apply_aliases<'source>(
        namespaces: &mut Namespaces<'source>,
        aliases: Vec<(&[String], Target<'source>)>,
    ) {
        for (path, target) in aliases {
            if target.symbol.kinds.contains(&SymbolKind::Type)
                || RustSymbolKind::Module.matches(target.symbol.kind)
            {
                insert(&mut namespaces.types, path.to_vec(), target);
            } else {
                insert(&mut namespaces.values, path.to_vec(), target);
            }
        }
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
                    .saturating_mul(std::mem::size_of::<Glob>()),
                tracker,
            )
        });
        self.aliases.iter().fold(
            (
                named
                    .saturating_add(globs)
                    .saturating_add(std::mem::size_of_val(self.aliases.as_ref())),
                tracker,
            ),
            |(bytes, tracker), alias| {
                let (path, tracker) = alias.path.get_heap_size_with_tracker(tracker);
                let (file, tracker) = alias.file.get_heap_size_with_tracker(tracker);
                (bytes.saturating_add(path).saturating_add(file), tracker)
            },
        )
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
            for imported in file.facts.rust_uses() {
                work.charge();
                if file.conditional(imported.range) {
                    continue;
                }
                if imported.glob {
                    self.globs
                        .entry(file.document.path.clone())
                        .or_default()
                        .push(Glob {
                            range: imported.range,
                            scope: imported.scope,
                        });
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
                let Some(binding) = file.facts.bindings().iter().find(|binding| matches!(binding.kind, StaticBindingKind::RustUse { path } if path == imported.range)) else { continue; };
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
                            !namespaces.types.contains_key(&local)
                                && !namespaces.values.contains_key(&local)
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
                        written: imported.range,
                    },
                );
            }
        }
        Some(())
    }

    fn index_aliases<'source>(
        namespaces: &Namespaces<'source>,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
    ) -> Option<Box<[Alias]>> {
        let mut aliases = Vec::new();
        let mut declarations = BTreeMap::new();
        for file in files
            .values()
            .filter(|file| file.language == Some(ShippedLanguage::Rust))
        {
            for (ordinal, symbol) in file.document.facts.symbols().iter().enumerate() {
                work.charge();
                let target = Target {
                    file: file.document,
                    symbol,
                };
                // A declaration in a module only an inactive or unknown configuration
                // admits is never an alias endpoint.
                if RustSymbolKind::Impl.matches(symbol.kind)
                    || file.conditional(symbol.item_range)
                    || namespaces
                        .module_at(file.document.path.as_str(), symbol.item_range.start, work)
                        .is_none()
                {
                    continue;
                }
                let identity = rift_core::declaration_address(
                    ShippedLanguage::Rust.name(),
                    file.document.placement.identity_path(),
                    &symbol.qualified_name,
                    0,
                );
                declarations
                    .entry(identity)
                    .and_modify(|entry| *entry = None)
                    .or_insert(Some((target, ordinal)));
            }
        }
        for file in files
            .values()
            .filter(|file| file.language == Some(ShippedLanguage::Rust))
        {
            for alias in file.document.placement.aliases() {
                work.charge();
                let Some((target, ordinal)) =
                    declarations.get(&alias.target_identity).copied().flatten()
                else {
                    continue;
                };
                let path = rift_protocol::identity::SymbolAddress::parse(alias.identity.as_str())
                    .ok()?
                    .qualified_path()
                    .clone();
                aliases.push(Alias {
                    path,
                    file: target.file.path.clone(),
                    ordinal,
                });
            }
        }
        Some(aliases.into_boxed_slice())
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
