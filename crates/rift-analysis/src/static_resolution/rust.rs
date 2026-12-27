//! Resolves Rust paths admitted by the captured crate and module inventory.

mod alias_rows;
mod deref;
mod edited_bodies;
mod extern_crates;
mod field_sites;
mod imports;
mod late;
mod local_crates;
mod macro_calls;
pub(super) use macro_calls::admit_macro_imports;
mod members;
mod module_selection;
mod receiver_depth;
mod receivers;
mod references;
mod returns;
mod sorted_map;
mod stated_rows;
mod value_reads;

/// Nested receiver lookups one site recurses through. The recursion follows initializers,
/// calls and returns, so a recursive function would recurse forever without it.
const RECEIVER_DEPTH_MAX: usize = 64;

use rift_syntax::ShippedLanguage;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::ProjectPath;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::SymbolKind;
use rift_syntax::{
    ByteRange, RustKeyword, RustSymbolKind, StaticBindingKind, StaticCall, StaticCallLookup,
    StaticCallMatch, StaticCallee, SyntaxSymbol,
};

use self::receiver_depth::{ReceiverDepth, ReceiverLookup};
use self::receivers::ArgumentSite;
use super::replay::askers::{Form, Stage};
use super::replay::changed_rows::ChangedRows;
use super::replay::is_rust_module;
use super::replay::lookups::{
    Cell, Key, Row, Table, TableName, record_declarations, record_module,
};
use super::{Binding, File, StaticSource, Target, Work};
use crate::analyzer::module::{CargoTargets, ManifestChanges};
pub(super) use alias_rows::AliasRows;
use alias_rows::Items;
pub(super) use edited_bodies::EditedBodies;
pub(super) use imports::Imports;
pub(super) use late::{RustLate, RustLateInputs, RustLibraryRoot};
pub(super) use members::PreparedMembers;
pub(super) use module_selection::ModuleSelection;
use module_selection::Reselected;
pub(super) use returns::PreparedReturns;
use stated_rows::{FileModulePaths, Placed, Restated, STATED, Sources, Stated};
pub(super) use stated_rows::{StatedRows, always_listed};

/// Whether an item that a replaced prelude attribute adds to a block can take the path
/// written at `path`. Such an item captures only the first segment of a relative path:
/// a path that starts at the crate root, `self`, `super`, `Self` or an extern crate
/// names the same item either way. A module cannot gain a second item of a name it
/// declares, so only blocks make a use unproved.
pub(super) fn replaced_item_use(file: &File<'_>, path: ByteRange) -> bool {
    file.document.placement.rust_replaced_block_encloses(path)
        && file.text(path).is_none_or(|text| {
            let text = text.trim_start();
            let first = text.split("::").next().unwrap_or(text).trim_end();
            ![
                RustKeyword::Crate,
                RustKeyword::SelfValue,
                RustKeyword::Super,
                RustKeyword::SelfType,
            ]
            .iter()
            .any(|keyword| keyword.matches(first))
                && !first.is_empty()
        })
}

pub(super) enum ExternCallee<'source> {
    Local(Target<'source>),
    Runtime(Vec<String>),
}

/// One crate among those that compile a file: the crate a call is read in, the crate that
/// declares its callee, or the crate of the value it returns.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ReadCrate<'source> {
    path: &'source str,
    /// The position among the file's crate contexts; `None` is the file's own crate.
    context: Option<usize>,
}

impl<'source> ReadCrate<'source> {
    /// The crate `file` is read in.
    pub(super) fn reader(file: &File<'source>) -> Self {
        Self {
            path: file.document.path.as_str(),
            context: file.rust_crate_context,
        }
    }

    /// The own crate of the file that declares `target`: the one a dependent names by
    /// its crate name.
    fn own(target: Target<'source>) -> Self {
        Self {
            path: target.file.path.as_str(),
            context: None,
        }
    }
}

/// Qualified Rust declarations grouped by their admitted crate and module path.
///
/// The passes over one file are replayed while everything they read holds, so each lookup is
/// recorded. A row that several files decide is in a [`Table`] or in `stated`, whose lookups
/// record it. The other fields need none: `shared_files` and `placed` follow from the
/// placements of the shared sources, and a file whose other placements differ counts as
/// changed (`StaticReplay::succession`); no pass reads `crate_roots`; `calls` and `bounds`
/// state one file each, which the pass reads through `source_files` or records with
/// [`record_declarations`].
pub(super) struct Namespaces<'source> {
    /// What each file states by itself. The tables no later stage adds to are read here.
    pub(super) stated: Arc<StatedRows>,
    /// The names exports give declarations of other modules. With them the types and
    /// values the files state are finished.
    pub(super) aliases: Arc<AliasRows>,
    /// The form in which the types and values are read: as the files state them until the
    /// imports are prepared, then with the aliases.
    item_stage: Stage,
    shared_files: BTreeMap<(&'source str, &'source SymbolAddress), FileModulePaths>,
    placed: Placed<'source>,
    /// The file scopes where type aliases declare their right-hand types.
    source_files: super::replay::Files<'source>,
    methods: Table<Vec<String>, Vec<Method<'source>>>,
    members: Table<Vec<String>, Option<Target<'source>>>,
    calls: BTreeMap<&'source str, StaticCallLookup<'source>>,
    field_types: Table<Vec<String>, FieldType<'source>>,
    /// The nominal type of each field of a file in each other crate that declares it, by
    /// the position of that crate among the file's crate contexts.
    context_field_types: Table<(&'source str, usize, ByteRange), FieldType<'source>>,
    bounds: BTreeMap<(&'source str, ByteRange), Vec<ByteRange>>,
    return_owners: Table<(&'source str, ByteRange), CallableReturn<'source>>,
    /// The return owners of each shared placement, read in the crate of that placement.
    shared_return_owners:
        Table<(&'source str, &'source SymbolAddress, ByteRange), CallableReturn<'source>>,
    /// The return owners of each file in each other crate that declares it, by the
    /// position of that crate among the file's crate contexts.
    context_return_owners: Table<(&'source str, usize, ByteRange), CallableReturn<'source>>,
    local_deref: Table<deref::WrapperKey<'source>, Option<deref::Implementation<'source>>>,
    referents: Table<(&'source str, ByteRange), (Target<'source>, Target<'source>)>,
    /// The crate root of each crate name and each target crate key: `None` when library
    /// roots of several packages share the name.
    crate_roots: BTreeMap<String, Option<&'source str>>,
    single_roots: Table<String, local_crates::SingleRoot>,
    /// The crate keys of the files of a target that shares its crate name with another
    /// crate, its own first: see [`module_selection`].
    crate_keys: Table<&'source str, Vec<String>>,
    local_crates: local_crates::LocalCrates,
    pub(super) module_selection: Arc<ModuleSelection>,
    pub(super) cargo_targets: Arc<CargoTargets>,
    /// What the module selection decided differently for single files; `None` when it was
    /// built from every file.
    reselected: Option<Reselected>,
    /// The rows that differ from the earlier publication's, for each table updated from it.
    pub(super) changed_rows: Arc<ChangedRows>,
    /// The files whose stated rows are those of the earlier publication.
    pub(super) reused_module_files: usize,
    pub(super) imports: Arc<Imports>,
    pub(super) reused_imports: bool,
    pub(super) member_types: Option<Arc<PreparedMembers>>,
    pub(super) reused_member_types: bool,
    pub(super) returns: Option<Arc<PreparedReturns>>,
    pub(super) reused_returns: bool,
}

impl Default for Namespaces<'_> {
    fn default() -> Self {
        Self {
            stated: Arc::default(),
            aliases: Arc::default(),
            item_stage: STATED,
            shared_files: BTreeMap::new(),
            placed: Placed::new(),
            source_files: super::replay::Files::default(),
            methods: Table::new(TableName::Methods),
            members: Table::new(TableName::Members),
            calls: BTreeMap::new(),
            field_types: Table::new(TableName::FieldTypes),
            context_field_types: Table::new(TableName::ContextFieldTypes),
            bounds: BTreeMap::new(),
            return_owners: Table::new(TableName::ReturnOwners),
            shared_return_owners: Table::new(TableName::SharedReturnOwners),
            context_return_owners: Table::new(TableName::ContextReturnOwners),
            local_deref: Table::new(TableName::LocalDeref),
            referents: Table::new(TableName::Referents),
            crate_roots: BTreeMap::new(),
            single_roots: Table::new(TableName::CrateRoots),
            crate_keys: Table::new(TableName::CrateKeys),
            local_crates: local_crates::LocalCrates::default(),
            module_selection: Arc::default(),
            cargo_targets: Arc::default(),
            reselected: None,
            changed_rows: Arc::default(),
            reused_module_files: 0,
            imports: Arc::default(),
            reused_imports: false,
            member_types: None,
            reused_member_types: false,
            returns: None,
            reused_returns: false,
        }
    }
}

/// The module files each crate selected in the earlier publication, with what differs since.
pub(super) struct PriorModules<'previous> {
    pub(super) selection: &'previous Arc<ModuleSelection>,
    pub(super) targets: &'previous Arc<CargoTargets>,
    pub(super) stated: &'previous Arc<StatedRows>,
    pub(super) aliases: &'previous Arc<AliasRows>,
    /// The Rust files that were added, removed or changed, those with another
    /// configuration or other placements included.
    pub(super) changed: Vec<ProjectPath>,
    pub(super) manifests: ManifestChanges,
}

/// The files that state their rows again: those that differ, and those with other crate
/// keys or another admission as a module file.
fn touched(changed: &[ProjectPath], reselected: &Reselected) -> BTreeSet<ProjectPath> {
    changed
        .iter()
        .chain(reselected.keys.keys())
        .chain(&reselected.admission)
        .cloned()
        .collect()
}

/// What an earlier publication with the same configuration and target prepared.
#[derive(Default)]
pub(super) struct PreparedRust<'previous> {
    pub(super) modules: Option<PriorModules<'previous>>,
    pub(super) tables: Option<PriorTables<'previous>>,
}

/// The tables that follow from the stated rows of every Rust file and from what the files
/// write in `use` items, implementation headers, fields and signatures. They stand while no
/// stated row differs and no file differs but by the text of a function body.
#[derive(Default)]
pub(super) struct PriorTables<'previous> {
    pub(super) imports: Option<&'previous Arc<Imports>>,
    pub(super) member_types: Option<&'previous Arc<PreparedMembers>>,
    pub(super) returns: Option<&'previous Arc<PreparedReturns>>,
    /// The files with an edited body. What they declare moved, and the types of the fields
    /// and callables they declare are read again: an item in the body can state others.
    pub(super) bodies: EditedBodies,
}

#[derive(Clone, Copy)]
struct Method<'source> {
    target: Target<'source>,
    implementation: &'source rift_syntax::StaticInherentImpl,
}

fn path_cells(path: &[String], cells: &mut Vec<Cell>) {
    cells.push(Cell::Count(path.len()));
    cells.extend(path.iter().map(|part| Cell::text(part)));
}

/// The implementation header is read only after [`Namespaces::methods_at`] recorded the
/// file of the method.
impl Row for Method<'_> {
    fn cells(&self, cells: &mut Vec<Cell>) {
        self.target.cells(cells);
    }
}

impl Row for ReadCrate<'_> {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.push(Cell::text(self.path));
        cells.push(self.context.map_or(Cell::Nothing, Cell::Count));
    }
}

impl Row for CallableReturn<'_> {
    fn cells(&self, cells: &mut Vec<Cell>) {
        self.owner.cells(cells);
        cells.push(Cell::Range(self.written));
        self.ended.cells(cells);
    }
}

impl Row for FieldType<'_> {
    fn cells(&self, cells: &mut Vec<Cell>) {
        self.owner.cells(cells);
        self.ended.cells(cells);
    }
}

#[derive(Clone, Copy)]
enum Namespace {
    Type,
    Value,
    ConstantOrStatic,
}

#[derive(Clone, Copy)]
enum GlobTarget<'source> {
    /// The one declaration the glob imports, with the crate its path ends in.
    Resolved(Target<'source>, ReadCrate<'source>),
    Ambiguous,
}

impl<'source> GlobTarget<'source> {
    fn target(self) -> Option<Target<'source>> {
        self.in_crate().map(|(target, _)| target)
    }

    fn in_crate(self) -> Option<(Target<'source>, ReadCrate<'source>)> {
        match self {
            Self::Resolved(target, ended) => Some((target, ended)),
            Self::Ambiguous => None,
        }
    }
}

/// A declaration found below a glob-imported head, in the crate that glob import ends in
/// unless the rest of the path leaves the crate `reader` that reads it.
fn ended_through<'source>(
    reader: ReadCrate<'source>,
    imported: Option<ReadCrate<'source>>,
    (target, ended): (Target<'source>, ReadCrate<'source>),
) -> (Target<'source>, ReadCrate<'source>) {
    let ended = match imported {
        Some(imported) if ended == reader => imported,
        _ => ended,
    };
    (target, ended)
}

#[derive(Clone, Copy)]
struct CallableReturn<'source> {
    owner: Target<'source>,
    written: ByteRange,
    /// The crate the declared type resolves in, when it leaves the crate that reads it.
    ended: Option<ReadCrate<'source>>,
}

impl<'source> CallableReturn<'source> {
    /// The crate of the returned value when `declared` declares the callable: the crate
    /// its declared type resolves in.
    pub(super) fn owner_crate(&self, declared: ReadCrate<'source>) -> ReadCrate<'source> {
        self.ended.unwrap_or(declared)
    }
}

/// The nominal type a field declares, read in one crate that declares the field.
#[derive(Clone, Copy)]
struct FieldType<'source> {
    owner: Target<'source>,
    /// The crate the declared type resolves in, when it leaves the crate that reads it.
    ended: Option<ReadCrate<'source>>,
}

impl<'source> Namespaces<'source> {
    /// The table with this name, when it is one of these. The others are read as the files
    /// state them, and `changed_rows` names their differing rows.
    pub(super) fn table(&self, name: TableName) -> Option<&dyn super::replay::lookups::Answering> {
        let table: &dyn super::replay::lookups::Answering = match name {
            TableName::Methods => &self.methods,
            TableName::Members => &self.members,
            TableName::FieldTypes => &self.field_types,
            TableName::ContextFieldTypes => &self.context_field_types,
            TableName::ReturnOwners => &self.return_owners,
            TableName::SharedReturnOwners => &self.shared_return_owners,
            TableName::ContextReturnOwners => &self.context_return_owners,
            TableName::LocalDeref => &self.local_deref,
            TableName::Referents => &self.referents,
            TableName::Imports => &self.imports.named,
            TableName::CrateRoots => &self.single_roots,
            TableName::CrateKeys => &self.crate_keys,
            TableName::LinkingCrates => &self.local_crates.linking,
            TableName::CrateDependencies => &self.local_crates.dependencies,
            _ => return None,
        };
        Some(table)
    }

    pub(super) fn edge_type_target(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.edge_type_target_in_crate(file, range, work)
            .map(|(target, _)| target)
    }

    /// The type a written type path names, with the crate the path ends in.
    pub(super) fn edge_type_target_in_crate(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        if file.conditional(range) || replaced_item_use(file, range) {
            return None;
        }
        self.module(file, range.start, work)?;
        self.type_target_in_crate(file, range, work)
    }

    fn type_target(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.type_target_in_crate(file, range, work)
            .map(|(target, _)| target)
    }

    fn type_target_in_crate(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        let reader = ReadCrate::reader(file);
        let read = |target| (target, reader);
        if let Some(target) = file.target_at(range)
            && structural_owner(target)
        {
            return self.available(target).then_some(read(target));
        }
        if RustKeyword::SelfType.matches(file.text(range)?)
            && let Some(owner) = self.structural_self(file, range.start)
        {
            return Some(read(owner));
        }
        if file.text(range)?.starts_with('(') {
            let crate_name = self.module(file, range.start, work)?.first()?.clone();
            let name = file.text(range)?.split_whitespace().collect::<String>();
            work.charge();
            return self
                .structural_type(&crate_name, &name)
                .filter(|target| self.available(*target))
                .map(read);
        }
        let parts = path_segments(file.text(range)?, work)?;
        if let [head, name] = parts.as_slice()
            && RustKeyword::SelfType.matches(head)
            && let Some(target) = Self::associated_type(file, range.start, name)
        {
            return self.available(target).then_some(read(target));
        }
        if let [name] = parts.as_slice()
            && let Some(target) = self.local_type(file, range.start, name, work).ok()?
        {
            return self.available(target).then_some(read(target));
        }
        let (path, imported) = self.resolved_path_in_crate(file, range.start, &parts, work)?;
        self.lookup_in_crate(file, range.start, &path, Namespace::Type, work)
            .map(|found| ended_through(reader, imported, found))
            .or_else(|| {
                self.members
                    .get(&path)
                    .copied()
                    .flatten()
                    .filter(|target| {
                        !self.has_item(TableName::Types, &path)
                            && target.symbol.kinds.contains(&SymbolKind::Type)
                            && self.available(*target)
                    })
                    .map(read)
            })
    }

    /// The associated type `Self::name` of the implementation around `position`, whatever
    /// other implementations of the type declare.
    fn associated_type(file: &File<'source>, position: u64, name: &str) -> Option<Target<'source>> {
        let implementation = enclosing_inherent_impl(file, position)?;
        let header = file.target_at(implementation.type_path)?;
        let qualified = format!("{}::{name}", header.symbol.qualified_name);
        file.named(qualified.as_str())
            .find(|symbol| {
                symbol.kinds.contains(&SymbolKind::Type)
                    && implementation.range.encloses(symbol.item_range)
            })
            .map(|symbol| Target {
                file: file.document,
                symbol,
            })
    }

    /// A type item in a block can be used only inside its own module. A nearer type
    /// import or type parameter takes precedence, while a value-only import can coexist.
    fn local_type(
        &self,
        file: &File<'source>,
        position: u64,
        name: &str,
        work: &mut Work,
    ) -> Result<Option<Target<'source>>, ()> {
        let binding = match file.binding(
            name,
            position,
            |kind| kind == StaticBindingKind::RustBlockType,
            work,
        ) {
            Binding::Found(binding) => binding,
            Binding::Missing => return Ok(None),
            Binding::Blocked => return Err(()),
        };
        let module = self.module(file, position, work).ok_or(())?;
        if self.module(file, binding.name.start, work) != Some(module) {
            return Ok(None);
        }
        match file.binding(name, position, is_type_binding, work) {
            Binding::Found(closer)
                if closer.scope != binding.scope && binding.scope.encloses(closer.scope) =>
            {
                let StaticBindingKind::RustUse { path } = closer.kind else {
                    return Err(());
                };
                let imported = self.import_path(file, path, work).ok_or(())?;
                if let Some(target) =
                    self.lookup(file, path.start, &imported, Namespace::Type, work)
                {
                    return Ok(Some(target));
                }
                if self
                    .lookup(file, path.start, &imported, Namespace::Value, work)
                    .is_none()
                    && self
                        .lookup(
                            file,
                            path.start,
                            &imported,
                            Namespace::ConstantOrStatic,
                            work,
                        )
                        .is_none()
                {
                    return Err(());
                }
            }
            Binding::Blocked => return Err(()),
            _ => {}
        }
        file.target_at(binding.name)
            .filter(|target| {
                // A type inside a const or static initializer can be stored with
                // a module name. The block binding cannot justify that endpoint.
                target.symbol.kinds.contains(&SymbolKind::Type)
                    && !file.is_module_item(target.symbol)
            })
            .map(Some)
            .ok_or(())
    }

    fn local_named(
        file: &File<'source>,
        position: u64,
        name: &str,
        work: &mut Work,
        accepts: impl Fn(Target<'source>) -> bool,
    ) -> Option<Target<'source>> {
        let enclosing = file.enclosing_callable(ByteRange {
            start: position,
            end: position,
        })?;
        let mut container = enclosing.symbol.qualified_name.as_str();
        loop {
            work.charge();
            let qualified = format!("{container}::{name}");
            if let Some(target) = file
                .qualified_target(&qualified)
                .filter(|target| accepts(*target))
            {
                return Some(target);
            }
            container = container.rsplit_once("::")?.0;
            // Items declared in a body are in scope there; an implementation's or trait's
            // associated items are reachable only through a path such as `Self::Name`.
            file.qualified_target(container)
                .filter(|target| target.symbol.kinds.contains(&SymbolKind::Callable))?;
        }
    }

    pub(super) fn new(
        files: &Arc<BTreeMap<&'source str, File<'source>>>,
        shared: &'source [StaticSource<'source>],
        input: &crate::ModulePlacementInput<'_>,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
        previous: PreparedRust<'_>,
    ) -> Option<Self> {
        let mut namespaces = Self {
            source_files: super::replay::Files(Arc::clone(files)),
            ..Self::default()
        };
        let PreparedRust { modules, tables } = previous;
        let files = files.as_ref();
        let targets = Arc::new(crate::analyzer::module::cargo_targets(input, files));
        namespaces.cargo_targets = Arc::clone(&targets);
        let modules = modules.map(|modules| PriorModules {
            manifests: modules.manifests.with_targets(modules.targets, &targets),
            ..modules
        });
        if let Some(modules) = &modules {
            rift_tracing::info!(
                component = "analysis",
                operation = "analysis.static_rust_manifests",
                packages = modules.manifests.packages().len(),
                roots = modules.manifests.roots().len(),
                files = modules.changed.len(),
                "Compared the Cargo manifests with the earlier publication"
            );
        }
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_modules",
            {
                let selection = rift_tracing::traced!(
                    component = "analysis",
                    operation = "analysis.static_rust_module_selection",
                    { namespaces.select_modules(input, files, &targets, work, modules.as_ref()) }
                );
                rift_tracing::info!(
                    component = "analysis",
                    operation = "analysis.static_rust_module_selection",
                    updated = namespaces.reselected.is_some(),
                    rekeyed = namespaces
                        .reselected
                        .as_ref()
                        .map_or(0, |reselected| reselected.keys.len()),
                    "Selected the module files of each crate"
                );
                namespaces.module_selection = selection;
                rift_tracing::traced!(
                    component = "analysis",
                    operation = "analysis.static_rust_stated_rows",
                    {
                        let previous = modules
                            .as_ref()
                            .map(|modules| (modules.stated, modules.changed.as_slice()));
                        namespaces.place_shared(files, shared);
                        namespaces.state_rows(files, admitted_binding, work, previous);
                    }
                );
            }
        );
        let tables = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_imports",
            {
                let roots = namespaces.stated.roots().iter().map(|(name, roots)| {
                    let roots = roots
                        .iter()
                        .filter_map(|path| files.get_key_value(path.as_str()))
                        .map(|(&path, _)| path);
                    (name.clone(), roots.collect())
                });
                namespaces.crate_roots = local_crates::crate_roots(roots.collect(), work);
                for (name, root) in &namespaces.crate_roots {
                    let single = local_crates::SingleRoot(root.is_some());
                    namespaces.single_roots.insert(name.clone(), single);
                }
                namespaces.local_crates = local_crates::LocalCrates::from_manifests(
                    input,
                    &namespaces.crate_roots,
                    &targets,
                    namespaces.crate_keys.prepared_rows(),
                    files,
                    work,
                )?;
                namespaces.place_aliases(files, work, modules.as_ref());
                let changed = &namespaces.changed_rows;
                let same_rows = changed.covers(TableName::Files) && changed.len() == 0;
                let tables = tables.filter(|_| same_rows).unwrap_or_default();
                let (imports, reused) = Imports::prepare(&namespaces, files, work, tables.imports)?;
                namespaces.item_stage = Stage::FINISHED;
                namespaces.imports = imports;
                namespaces.reused_imports = reused;
                tables
            }
        );
        namespaces.prepare_members(files, work, &tables, input.namespace().is_local())?;
        namespaces.index_shared_members(shared, input, admitted_binding, work);
        namespaces.index_context_returns(files, input, admitted_binding, work);
        // Every test that publishes twice compares the tables it takes over with new ones.
        #[cfg(test)]
        if tables.imports.is_some() {
            namespaces.check_prepared(shared, input, admitted_binding);
        }
        Some(namespaces)
    }

    /// Selects the module files each crate compiles, from the earlier selection when there
    /// is one, and takes over the crate keys of the files.
    fn select_modules(
        &mut self,
        input: &crate::ModulePlacementInput<'_>,
        files: &BTreeMap<&'source str, File<'source>>,
        targets: &BTreeMap<String, crate::analyzer::module::CargoTarget>,
        work: &mut Work,
        previous: Option<&PriorModules<'_>>,
    ) -> Arc<ModuleSelection> {
        let roots = local_crates::target_root_keys(input, files, targets, work);
        let held = previous.map(|modules| (modules.selection.as_ref(), modules.changed.as_slice()));
        let (selection, reselected) = ModuleSelection::updated(held, files, roots);
        // Every test that publishes twice compares the update with a selection built from
        // every file.
        #[cfg(test)]
        if let Some((_, changed)) = held {
            let roots = local_crates::target_root_keys(input, files, targets, &mut Work::new());
            assert_eq!(
                selection,
                ModuleSelection::updated(None, files, roots).0,
                "the module selection after a change of {changed:?}"
            );
        }
        self.reselected = held.map(|_| reselected);
        work.used = work.used.saturating_add(selection.used());
        let keys = selection.keys().filter_map(|(path, keys)| {
            let (&path, _) = files.get_key_value(path.as_str())?;
            Some((path, keys.clone()))
        });
        self.crate_keys.set_rows(keys.collect());
        Arc::new(selection)
    }

    /// Takes over what the files state by themselves: from the earlier rows where there
    /// are some, except for the files that differ, have other crate keys or other
    /// placements, or are left out or admitted now and were not. The tables later stages
    /// add to start with these rows.
    fn state_rows(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        admitted: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
        previous: Option<(&Arc<StatedRows>, &[ProjectPath])>,
    ) {
        let rust = |file: &&File<'source>| file.language == Some(ShippedLanguage::Rust);
        let every = || {
            let rust = files.values().filter(rust);
            rust.map(|file| file.document.path.clone())
                .collect::<BTreeSet<_>>()
        };
        let keyed = self.crate_keys.prepared_rows();
        let state = |path: &ProjectPath| {
            let Some(file) = files.get(path.as_str()).filter(rust) else {
                return Restated::default();
            };
            let keys = keyed.get(path.as_str()).map(Vec::as_slice);
            let selected = !self.module_selection.leaves_out(path.as_str());
            let placed = self
                .placed
                .get(path.as_str())
                .map_or(&[][..], Vec::as_slice);
            Restated::of(file, placed, (keys, selected), admitted)
        };
        let sources = Sources {
            files,
            placed: &self.placed,
        };
        let (stated, changed, restated) =
            if let (Some((held, changed)), Some(reselected)) = (previous, &self.reselected) {
                let touched = touched(changed, reselected);
                let stated = StatedRows::updated(Some(held), &touched, state);
                let rows = stated.changed_since(held, &touched, sources);
                // Every test that publishes twice compares the update with rows stated by
                // every file.
                #[cfg(test)]
                stated.check_update(
                    &StatedRows::updated(None, &every(), state),
                    (held, &rows),
                    &touched,
                    sources,
                );
                let restated = touched.iter().filter(|path| stated.has(path)).count();
                (stated, rows, restated)
            } else {
                let stated = StatedRows::updated(None, &every(), state);
                let restated = stated.file_count();
                (stated, ChangedRows::default(), restated)
            };
        work.used = work.used.saturating_add(stated.used());
        rift_tracing::info!(
            component = "analysis",
            operation = "analysis.static_rust_stated_rows",
            files = stated.file_count(),
            restated,
            changed_rows = changed.len(),
            "Stated the rows of the Rust files"
        );
        self.reused_module_files = stated.file_count().saturating_sub(restated);
        self.stated = Arc::new(stated);
        self.changed_rows = Arc::new(changed);
        self.start_tables();
    }

    /// Fills the tables later stages add to with the stated rows.
    fn start_tables(&mut self) {
        let members = self.bound_rows(TableName::Members).collect();
        let methods = self.bound_methods().collect();
        self.members.set_rows(members);
        self.members.set_stage(STATED);
        self.methods.set_rows(methods);
        self.methods.set_stage(STATED);
    }

    /// Finds the declarations the aliases name: from the earlier aliases where there are
    /// some, except for those of a file that states its rows again and those onto one.
    fn place_aliases(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
        previous: Option<&PriorModules<'_>>,
    ) {
        let every = || {
            let rust = files
                .values()
                .filter(|file| file.language == Some(ShippedLanguage::Rust));
            rust.map(|file| file.document.path.clone())
                .collect::<BTreeSet<_>>()
        };
        let Some((modules, reselected)) = previous.zip(self.reselected.as_ref()) else {
            let (aliases, _) = AliasRows::updated(self, files, None, &every(), false);
            work.used = work.used.saturating_add(aliases.used());
            self.aliases = Arc::new(aliases);
            return;
        };
        let touched = touched(&modules.changed, reselected);
        let reopened = self.reopens_modules(modules.stated);
        let held = modules.aliases.as_ref();
        let (aliases, keys) = AliasRows::updated(self, files, Some(held), &touched, reopened);
        // Every test that publishes twice compares the update with the aliases of every file.
        #[cfg(test)]
        assert_eq!(
            aliases,
            AliasRows::updated(self, files, None, &every(), false).0,
            "the aliases after a change of {touched:?}"
        );
        work.used = work.used.saturating_add(aliases.used());
        self.aliases = Arc::new(aliases);
        let sources = Sources {
            files,
            placed: &self.placed,
        };
        let earlier = Items {
            stated: modules.stated,
            aliases: held,
        };
        let items = Items {
            stated: &self.stated,
            aliases: &self.aliases,
        };
        let changed = Arc::get_mut(&mut self.changed_rows).expect("no reader of the list yet");
        items.changed_since(earlier, keys, (&touched, sources), changed);
        #[cfg(test)]
        items.check_changes(earlier, (&touched, sources), changed);
    }

    /// Whether a module of a file that states its rows as before may exist now and did
    /// not, or the reverse. [`Self::module_in`] asks for the root of the crate and for the
    /// condition of every module on the way.
    fn reopens_modules(&self, previous: &StatedRows) -> bool {
        let rows = &self.changed_rows;
        let types = Form {
            table: TableName::Types,
            stage: STATED,
        };
        previous.roots() != self.stated.roots()
            || rows.of(TableName::ConditionalModules).next().is_some()
            || rows.of(TableName::InactiveModules).next().is_some()
            || rows.of(types).any(|(key, row)| {
                row.changes_presence()
                    && matches!(key, Key::Path(path)
                        if self.stated.row(TableName::InactiveModules, path).is_some())
            })
    }

    /// Adds the inherent methods and associated functions of each shared source under the
    /// type their implementation names in the crate of that placement, so a receiver or a
    /// type path there selects the member of its own crate. The declared return type of
    /// each callable there names its owner in that crate as well.
    fn index_shared_members(
        &mut self,
        shared: &'source [StaticSource<'source>],
        input: &crate::ModulePlacementInput<'_>,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
    ) {
        if shared.is_empty() {
            return;
        }
        let configurations = crate::analyzer::module::RustConfigurations::new(input);
        for document in shared {
            work.charge();
            let Some(facts) = super::admitted_facts(document) else {
                continue;
            };
            let configuration = configurations.file(document.path.as_str());
            let Some(file) = File::new(
                document,
                facts,
                Some(&configuration),
                admitted_binding,
                work,
            ) else {
                return;
            };
            for symbol in document.facts.symbols() {
                work.charge();
                if !symbol.kinds.contains(&SymbolKind::Callable)
                    || file.conditional(symbol.item_range)
                {
                    continue;
                }
                let Some(implementation) = inherent_member(&file, symbol) else {
                    continue;
                };
                let target = Target {
                    file: document,
                    symbol,
                };
                if !admitted_binding(target) {
                    continue;
                }
                let Some(mut path) = self
                    .type_target(&file, implementation.type_path, work)
                    .and_then(|owner| self.key_path(owner))
                else {
                    continue;
                };
                path.push(symbol.name.clone());
                insert(&mut self.members, path.clone(), target);
                self.methods.entry(path).or_default().push(Method {
                    target,
                    implementation,
                });
            }
            let Some(module) = document.placement.module() else {
                continue;
            };
            for &(name, result) in file.facts.declared_types() {
                work.charge();
                if let Some(returned) = self.declared_return(&file, name, result, work) {
                    self.shared_return_owners
                        .insert((document.path.as_str(), module, name), returned);
                }
            }
        }
    }

    /// Reads the declared return type of each callable, and the nominal type of each field,
    /// of a file another crate declares as well in that crate: a library and the binary
    /// named after its package share one crate name, and each resolves the type in its own
    /// module tree.
    fn index_context_returns(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        input: &crate::ModulePlacementInput<'_>,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
        work: &mut Work,
    ) {
        let contexts = self
            .crate_context_files()
            .map(|path| (path, self.crate_context_count(path)))
            .collect::<Vec<_>>();
        if contexts.is_empty() {
            return;
        }
        let configurations = crate::analyzer::module::RustConfigurations::new(input);
        for (path, count) in contexts {
            work.charge();
            let Some(primary) = files.get(path) else {
                continue;
            };
            let field = |symbol: &SyntaxSymbol| RustSymbolKind::Field.matches(symbol.kind);
            if primary.facts.declared_types().is_empty()
                && !primary.document.facts.symbols().iter().any(field)
            {
                continue;
            }
            let configuration = configurations.file(path);
            for context in 0..count {
                let Some(mut file) = File::new(
                    primary.document,
                    primary.facts,
                    Some(&configuration),
                    admitted_binding,
                    work,
                ) else {
                    return;
                };
                file.rust_crate_context = Some(context);
                for &(name, result) in file.facts.declared_types() {
                    work.charge();
                    if let Some(returned) = self.declared_return(&file, name, result, work) {
                        self.context_return_owners
                            .insert((path, context, name), returned);
                    }
                }
                for symbol in primary
                    .document
                    .facts
                    .symbols()
                    .iter()
                    .filter(|symbol| field(symbol))
                {
                    work.charge();
                    let target = Target {
                        file: primary.document,
                        symbol,
                    };
                    if let Some(name) = symbol.name_range
                        && self.available(target)
                        && let Some(declared) = self.declared_field_type(&file, target, work)
                    {
                        self.context_field_types
                            .insert((path, context, name), declared);
                    }
                }
            }
        }
    }

    /// The position, among the crate contexts of the file that declares `callable`, of the
    /// crate `declared`; `None` when that is the file's own crate. A file read in its own
    /// crate is read under its first crate key, a binary root included.
    fn callable_context(
        &self,
        declared: ReadCrate<'source>,
        callable: Target<'source>,
    ) -> Option<usize> {
        let keys = self.crate_keys.get(declared.path)?;
        let key = keys.get(declared.context.map_or(0, |context| context + 1))?;
        self.crate_keys
            .get(callable.file.path.as_str())?
            .iter()
            .position(|other| other == key)?
            .checked_sub(1)
    }

    /// The crate under the crate key `key` among those that compile the file of `target`.
    fn keyed_crate(&self, target: Target<'source>, key: &str) -> ReadCrate<'source> {
        let path = target.file.path.as_str();
        ReadCrate {
            path,
            context: self
                .crate_keys
                .get(path)
                .and_then(|keys| keys.iter().position(|other| other == key))
                .and_then(|position| position.checked_sub(1)),
        }
    }

    /// The return owner of a callable in the crate `declared` that declares it for the
    /// call: the one of its own placement for a shared source, the one of that crate for a
    /// file it declares beside the file's own crate, and the one of the callable's own
    /// crate otherwise.
    fn returned(
        &self,
        declared: ReadCrate<'source>,
        callable: Target<'source>,
    ) -> Option<&CallableReturn<'source>> {
        let path = callable.file.path.as_str();
        let name = callable.symbol.name_range?;
        if let Some(context) = self.callable_context(declared, callable) {
            return self.context_return_owners.get(&(path, context, name));
        }
        if let Some(module) = callable.file.placement.module()
            && self.shared_files.contains_key(&(path, module))
        {
            return self.shared_return_owners.get(&(path, module, name));
        }
        self.return_owners.get(&(path, name))
    }

    /// The owner the declared type `result` of the callable or field named at `name`
    /// selects in the crate `file` is read in.
    fn declared_return(
        &self,
        file: &File<'source>,
        name: ByteRange,
        result: ByteRange,
        work: &mut Work,
    ) -> Option<CallableReturn<'source>> {
        if file.declared_types.get(&name).copied().flatten() != Some(result)
            || file.conditional(result)
        {
            return None;
        }
        let callable = file.target_at(name).filter(|target| {
            target.symbol.kinds.contains(&SymbolKind::Callable)
                || RustSymbolKind::Field.matches(target.symbol.kind)
        })?;
        let reader = ReadCrate::reader(file);
        let (owner, ended) = self
            .edge_type_target_in_crate(file, result, work)
            .or_else(|| {
                if !RustKeyword::SelfType.matches(file.text(result)?) {
                    return None;
                }
                file.qualified_target(callable.symbol.container.as_deref()?)
                    .filter(|target| {
                        RustSymbolKind::Trait.matches(target.symbol.kind) && self.available(*target)
                    })
                    .map(|target| (target, reader))
            })?;
        Some(CallableReturn {
            owner,
            written: result,
            ended: (ended != reader).then_some(ended),
        })
    }

    fn prepare_members(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
        tables: &PriorTables<'_>,
        capture: bool,
    ) -> Option<()> {
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_members",
            {
                let (member_types, reused) = rift_tracing::traced!(
                    component = "analysis",
                    operation = "analysis.static_rust_member_types",
                    { PreparedMembers::prepare(self, files, work, tables, capture) }
                )?;
                self.members.set_stage(Stage::FINISHED);
                self.methods.set_stage(Stage::FINISHED);
                self.member_types = member_types;
                self.reused_member_types = reused;
                rift_tracing::traced!(
                    component = "analysis",
                    operation = "analysis.static_rust_bounds",
                    { self.index_bounds(files, work) }
                )?;
                let (returns, reused) = rift_tracing::traced!(
                    component = "analysis",
                    operation = "analysis.static_rust_returns",
                    { PreparedReturns::prepare(self, files, work, tables, capture) }
                );
                self.returns = returns;
                self.reused_returns = reused;
                rift_tracing::traced!(
                    component = "analysis",
                    operation = "analysis.static_rust_referents",
                    { self.index_referents(files, work) }
                )?;
            }
        );
        Some(())
    }

    fn initializer(&self, file: &File<'source>, range: ByteRange) -> StaticCallMatch<'source> {
        self.calls
            .get(file.document.path.as_str())
            .map_or(StaticCallMatch::Missing, |lookup| lookup.invocation(range))
    }

    fn member_call(&self, file: &File<'source>, range: ByteRange) -> StaticCallMatch<'source> {
        self.calls
            .get(file.document.path.as_str())
            .map_or(StaticCallMatch::Missing, |lookup| lookup.member(range))
    }

    fn admit_calls(
        &mut self,
        path: &'source str,
        facts: &'source rift_syntax::StaticFacts,
        work: &mut Work,
    ) {
        let count = facts.calls().len();
        if count == 0 {
            return;
        }
        work.used = work.used.saturating_add(count);
        self.calls.insert(path, facts.call_lookup());
    }

    fn index_returns(&mut self, files: &BTreeMap<&'source str, File<'source>>, work: &mut Work) {
        for (&path, file) in files.iter().filter(|(_, file)| {
            file.document.facts.shipped_language() == Some(ShippedLanguage::Rust)
        }) {
            self.admit_calls(path, file.facts, work);
            self.index_file_returns(file, work);
        }
    }

    fn index_file_returns(&mut self, file: &File<'source>, work: &mut Work) {
        let path = file.document.path.as_str();
        for &(name, result) in file.facts.declared_types() {
            work.charge();
            if let Some(returned) = self.declared_return(file, name, result, work) {
                self.return_owners.insert((path, name), returned);
            }
        }
    }

    /// Records the nominal type behind each `&T` / `&mut T` implementation owner: method
    /// and field lookup through such a receiver also reaches `T`'s members.
    fn index_referents(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
    ) -> Option<()> {
        for (&path, file) in files
            .iter()
            .filter(|(_, file)| file.language == Some(ShippedLanguage::Rust))
        {
            let deref_traits = deref::trait_headers(file, work)?;
            for implementation in file.facts.inherent_impls() {
                work.charge();
                if !deref_traits.is_empty() {
                    self.index_local_deref(file, implementation, &deref_traits, work);
                }
                let Some(owner) = file
                    .target_at(implementation.type_path)
                    .filter(|owner| structural_owner(*owner) && owner.symbol.name.starts_with('&'))
                else {
                    continue;
                };
                let Some(reference) = file.facts.references().iter().find(|reference| {
                    reference.role == rift_core::ReferenceRole::Type
                        && implementation.type_path.encloses(reference.target)
                }) else {
                    continue;
                };
                // Only `&`, a lifetime and `mut` may precede the referent's path.
                let Some(prefix) = file
                    .text(ByteRange {
                        start: implementation.type_path.start,
                        end: reference.target.start,
                    })
                    .and_then(|prefix| prefix.strip_prefix('&'))
                else {
                    continue;
                };
                let prefix = prefix.trim_start();
                let prefix = prefix
                    .strip_prefix('\'')
                    .map_or(prefix, |lifetime| {
                        lifetime.trim_start_matches(|character: char| {
                            character.is_alphanumeric() || character == '_'
                        })
                    })
                    .trim_start();
                let prefix = prefix
                    .strip_prefix(RustKeyword::Mut.as_str())
                    .unwrap_or(prefix);
                if !prefix.trim().is_empty() {
                    continue;
                }
                if let Some(referent) =
                    self.type_target(file, reference.target, work)
                        .filter(|referent| {
                            RustSymbolKind::Struct.matches(referent.symbol.kind)
                                || RustSymbolKind::Enum.matches(referent.symbol.kind)
                                || RustSymbolKind::Union.matches(referent.symbol.kind)
                        })
                {
                    self.referents
                        .insert((path, owner.symbol.item_range), (owner, referent));
                }
            }
        }
        Some(())
    }

    /// The nominal type a reference implementation owner refers to.
    fn referent(&self, owner: Target<'source>) -> Option<Target<'source>> {
        self.referents
            .get(&(owner.file.path.as_str(), owner.symbol.item_range))
            .map(|(_, referent)| *referent)
    }

    /// The owner whose fields a receiver of `owner` reads: a reference owner's referent.
    fn field_owner(&self, owner: Target<'source>) -> Target<'source> {
        self.referent(owner).unwrap_or(owner)
    }

    fn index_bounds(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
    ) -> Option<()> {
        for (&path, file) in files
            .iter()
            .filter(|(_, file)| file.language == Some(ShippedLanguage::Rust))
        {
            for &(name, bound) in file.facts.declared_types() {
                if file
                    .target_at(name)
                    .is_some_and(|target| target.symbol.kinds.contains(&SymbolKind::Callable))
                {
                    continue;
                }
                if file.conditional(name) {
                    continue;
                }
                work.charge();
                let Binding::Found(parameter) =
                    file.binding(file.text(name)?, name.start, is_type_binding, work)
                else {
                    continue;
                };
                if parameter.kind == StaticBindingKind::RustTypeParameter {
                    self.bounds
                        .entry((path, parameter.name))
                        .or_default()
                        .push(bound);
                }
            }
        }
        Some(())
    }

    fn index_members(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
        mut relocations: Option<&mut members::Relocations>,
    ) -> Option<()> {
        let mut members = BTreeMap::new();
        for (path, target) in self.members.take_rows() {
            work.charge();
            let canonical = if let Some(target) = target {
                let file = files.get(target.file.path.as_str())?;
                if let Some(implementation) = inherent_member(file, target.symbol)
                    && let Some(owner) = self.type_target(file, implementation.type_path, work)
                {
                    let mut canonical = self.key_path(owner)?;
                    canonical.push(target.symbol.name.clone());
                    Some(canonical)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(relocations) = relocations.as_deref_mut() {
                relocations.record(&path, Some(canonical.as_deref().unwrap_or(&path)));
            }
            members
                .entry(canonical.unwrap_or(path))
                .and_modify(|entry| *entry = None)
                .or_insert(target);
        }
        self.members.set_rows(members);
        Some(())
    }

    fn index_methods(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
        mut relocations: Option<&mut members::Relocations>,
    ) -> Option<()> {
        let mut methods = BTreeMap::<_, Vec<_>>::new();
        for (path, candidates) in self.methods.take_rows() {
            for method in candidates {
                work.charge();
                let file = files.get(method.target.file.path.as_str())?;
                let range = method.implementation.type_path;
                // The crate key tells the binary named after its package from the library.
                let canonical = self
                    .type_target(file, range, work)
                    .and_then(|owner| self.key_path(owner));
                let canonical = if let Some(mut canonical) = canonical {
                    canonical.push(path.last()?.clone());
                    Some(canonical)
                } else {
                    None
                };
                if let Some(relocations) = relocations.as_deref_mut() {
                    relocations.record(&path, canonical.as_deref());
                }
                if let Some(canonical) = canonical {
                    push_method(methods.entry(canonical).or_default(), method);
                }
            }
        }
        self.methods.set_rows(methods);
        Some(())
    }

    fn index_field_types(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
    ) {
        let mut types = BTreeMap::new();
        for (path, target) in self.bound_rows(TableName::Fields) {
            work.charge();
            if let Some(declared) = self.field_type_of(files, target, work) {
                types.insert(path, declared);
            }
        }
        self.field_types.set_rows(types);
    }

    /// The nominal type of the field a row of [`TableName::Fields`] names.
    fn field_type_of(
        &self,
        files: &BTreeMap<&'source str, File<'source>>,
        target: Option<Target<'source>>,
        work: &mut Work,
    ) -> Option<FieldType<'source>> {
        let target = target.filter(|target| {
            RustSymbolKind::Field.matches(target.symbol.kind) && self.available(*target)
        })?;
        let file = files.get(target.file.path.as_str())?;
        self.declared_field_type(file, target, work)
    }

    /// Fails unless the imports, members, methods, field types and return owners equal those
    /// of a build that takes nothing over, to the declaration.
    #[cfg(test)]
    fn check_prepared(
        &self,
        shared: &'source [StaticSource<'source>],
        input: &crate::ModulePlacementInput<'_>,
        admitted_binding: &impl Fn(Target<'source>) -> bool,
    ) {
        use super::replay::lookups::written_out;

        let files = &self.source_files.0;
        let none = PreparedRust::default();
        let work = &mut Work::new();
        let fresh = Self::new(files, shared, input, admitted_binding, work, none)
            .expect("the tables are built within the same bounds");
        let fresh = &fresh;

        let declared = |target: Target<'source>| {
            let file = std::ptr::from_ref(target.file).addr();
            (file, std::ptr::from_ref(target.symbol).addr())
        };
        let imports = |namespaces: &Self| {
            let rows = namespaces.imports.named.prepared_rows().iter();
            let rows = rows.map(|(path, export)| {
                let export = export.as_ref();
                (
                    path.clone(),
                    export.map(|export| (written_out(export), export.place)),
                )
            });
            (rows.collect::<Vec<_>>(), namespaces.imports.globs.clone())
        };
        assert_eq!(imports(self), imports(fresh), "the imports");
        let fields = |namespaces: &Self| {
            let rows = namespaces.field_types.prepared_rows().iter();
            rows.map(|(path, row)| (path.clone(), declared(row.owner), written_out(row)))
                .collect::<Vec<_>>()
        };
        assert_eq!(fields(self), fields(fresh), "the field types");
        let returns = |namespaces: &Self| {
            let rows = namespaces.return_owners.prepared_rows().iter();
            rows.map(|(&site, row)| (site, declared(row.owner), written_out(row)))
                .collect::<Vec<_>>()
        };
        assert_eq!(returns(self), returns(fresh), "the return owners");
        let members = |namespaces: &Self| {
            let rows = namespaces.members.prepared_rows().iter();
            rows.map(|(path, row)| (path.clone(), row.map(declared)))
                .collect::<Vec<_>>()
        };
        assert_eq!(members(self), members(fresh), "the members");
        let methods = |namespaces: &Self| {
            let rows = namespaces.methods.prepared_rows().iter();
            rows.map(|(path, row)| {
                let methods = row.iter().map(|method| {
                    let implementation = std::ptr::from_ref(method.implementation).addr();
                    (declared(method.target), implementation)
                });
                (path.clone(), methods.collect::<Vec<_>>())
            })
            .collect::<Vec<_>>()
        };
        assert_eq!(methods(self), methods(fresh), "the methods");
    }

    /// The nominal type the field `field` declares in the crate `file` is read in.
    fn declared_field_type(
        &self,
        file: &File<'source>,
        field: Target<'source>,
        work: &mut Work,
    ) -> Option<FieldType<'source>> {
        // Function-pointer annotations describe an invocation's return owner,
        // not a nominal value stored in the field itself.
        if field
            .symbol
            .name_range
            .is_some_and(|name| file.declared_types.contains_key(&name))
        {
            return None;
        }
        let reference = file.facts.references().iter().find(|reference| {
            reference.role == rift_core::ReferenceRole::Type
                && field.symbol.item_range.encloses(reference.target)
        })?;
        let reader = ReadCrate::reader(file);
        let (owner, ended) = self.edge_type_target_in_crate(file, reference.target, work)?;
        Some(FieldType {
            owner,
            ended: (ended != reader).then_some(ended),
        })
    }

    /// The nominal type of the field `field` at `path`, read in the crate `declared` that
    /// declares the field for the value, with the crate that type resolves in.
    pub(super) fn field_type(
        &self,
        declared: ReadCrate<'source>,
        field: Target<'source>,
        path: &[String],
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        let read = match self.callable_context(declared, field) {
            Some(context) => self.context_field_types.get(&(
                field.file.path.as_str(),
                context,
                field.symbol.name_range?,
            )),
            None => self.field_types.get(path),
        }?;
        Some((read.owner, read.ended.unwrap_or(declared)))
    }

    /// Takes in the other placements of each file several crates compile.
    fn place_shared(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        shared: &'source [StaticSource<'source>],
    ) {
        for document in shared {
            let Some((&path, _)) = files.get_key_value(document.path.as_str()) else {
                continue;
            };
            self.placed.entry(path).or_default().push(document);
            if let Some(module) = document.placement.module() {
                let paths = FileModulePaths {
                    base: document.placement.module_path().to_vec(),
                    inline: Vec::new(),
                };
                self.shared_files.insert((path, module), paths);
            }
        }
    }

    pub(super) fn call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.call_at_depth(file, call, work, ReceiverLookup::default().start())
    }

    fn call_at_depth(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
        depth: ReceiverDepth<'_, 'source>,
    ) -> Option<Target<'source>> {
        self.call_in_crate(file, call, work, depth)
            .map(|(target, _)| target)
    }

    /// The callable a call names, with the crate that declares it for this call: the
    /// crate the path of the call ends in, the crate of a method's receiver, or the own
    /// crate of a callable the call names through a dependency.
    fn call_in_crate(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
        depth: ReceiverDepth<'_, 'source>,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        if depth.is_spent() {
            return None;
        }
        if file.conditional(call.range) || replaced_item_use(file, call.callee_range) {
            return None;
        }
        self.module(file, call.range.start, work)?;
        let own = match call.callee {
            StaticCallee::Direct => self.direct_call(file, call, work),
            StaticCallee::Qualified => self.qualified_call(file, call, work, depth),
            StaticCallee::Member { receiver, member } => {
                self.receiver_method_at_depth(file, receiver, file.text(member)?, work, depth)
            }
            StaticCallee::Unsupported | StaticCallee::Constructor => return None,
        };
        if own.is_some() {
            return own;
        }
        if !matches!(call.callee, StaticCallee::Direct | StaticCallee::Qualified) {
            return None;
        }
        self.local_crate_call(file, call, work)
            .map(|target| (target, ReadCrate::own(target)))
    }

    pub(super) fn import(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.import_in_crate(file, range, work)
            .map(|(target, _)| target)
    }

    /// The declaration a `use` path names, with the crate the path ends in.
    fn import_in_crate(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        let path = self.import_path(file, range, work)?;
        self.lookup_in_crate(file, range.start, &path, Namespace::Value, work)
            .or_else(|| self.lookup_in_crate(file, range.start, &path, Namespace::Type, work))
    }

    fn import_path(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Vec<String>> {
        if file.conditional(range) || file.blocked(range.start) {
            return None;
        }
        let parts = file.use_parts(range, work)?;
        let parts = parts.iter().map(String::as_str).collect::<Vec<_>>();
        self.absolute_path(file, range.start, &parts, work)
    }

    pub(super) fn import_source(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let path = self.module(file, range.start, work)?;
        let namespace = self.file_module_paths(file)?;
        let scope = namespace
            .inline
            .iter()
            .find(|inline| inline.path.as_slice() == path)
            .map(|inline| inline.body)
            .map_or(
                rift_syntax::ScopeRange::File,
                rift_syntax::ScopeRange::Inner,
            );
        if file.rust_imports().at(range)?.scope != scope {
            return None;
        }
        self.item(TableName::Types, path).target().filter(|target| {
            RustSymbolKind::Module.matches(target.symbol.kind) && self.available(*target)
        })
    }

    fn written_import(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if file.conditional(range) || file.blocked(range.start) {
            return None;
        }
        let parts = file.use_parts(range, work)?;
        let parts = parts.iter().map(String::as_str).collect::<Vec<_>>();
        let path = self.absolute_path(file, range.start, &parts, work)?;
        let (_, parent) = path.split_last()?;
        let module = self
            .lookup(file, range.start, parent, Namespace::Type, work)
            .filter(|target| RustSymbolKind::Module.matches(target.symbol.kind))?;
        if self.import(file, range, work).is_some() {
            return Some(module);
        }
        let source = self.module(file, range.start, work)?;
        let mut current = path;
        // A local re-export chain can end at an authored external import. Only the actual
        // written local module is emitted as an endpoint; a re-export cycle ends nowhere.
        let mut visited = BTreeSet::new();
        while visited.insert(current.clone()) {
            work.charge();
            let export = self.imports.named.get(&current)?.as_ref()?;
            if !namespace_visible(source, &export.module, export.visibility.as_deref()) {
                return None;
            }
            if export.target.first() != source.first() {
                return Some(module);
            }
            if self
                .lookup(file, range.start, &export.target, Namespace::Type, work)
                .is_some()
                || self
                    .lookup(file, range.start, &export.target, Namespace::Value, work)
                    .is_some()
            {
                return Some(module);
            }
            current = export.target.clone();
        }
        None
    }

    /// Absolute path of one use declaration when no selected source declares its root.
    pub(super) fn spelled_use(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Vec<String>> {
        if file.conditional(range) {
            return None;
        }
        let parts = file.use_parts(range, work)?;
        self.undeclared_root(file, range.start, parts, work)
    }

    /// Absolute path an authored path spells through the file's use declarations when no
    /// selected source declares its root.
    pub(super) fn spelled_path(
        &self,
        file: &File<'source>,
        position: u64,
        text: &str,
        value: bool,
        work: &mut Work,
    ) -> Option<Vec<String>> {
        let text = text.strip_prefix("::").unwrap_or(text);
        let parts = path_segments(text, work)?;
        self.spelled_parts(file, position, &parts, value, work)
    }

    /// Resolve already parsed path segments through the file's use declarations.
    fn spelled_parts(
        &self,
        file: &File<'source>,
        position: u64,
        parts: &[&str],
        value: bool,
        work: &mut Work,
    ) -> Option<Vec<String>> {
        let range = ByteRange {
            start: position,
            end: position,
        };
        if file.conditional(range) {
            return None;
        }
        let (head, tail) = parts.split_first()?;
        let accepts = if value && tail.is_empty() {
            is_value_binding
        } else {
            is_type_binding
        };
        let spelled = match file.binding(head, position, accepts, work) {
            Binding::Found(binding) => {
                let StaticBindingKind::RustUse { path } = binding.kind else {
                    return None;
                };
                // A `use` of an enclosing module does not name anything inside an inline
                // child module; only a binding of the same module spells the path.
                if self.module(file, binding.name.start, work)?
                    != self.module(file, position, work)?
                {
                    return None;
                }
                let mut imported = file.use_parts(path, work)?;
                imported.extend(tail.iter().map(|part| (*part).to_owned()));
                imported
            }
            Binding::Missing => {
                if file.rust_imports().glob_applies(position) {
                    return None;
                }
                if value
                    && !tail.is_empty()
                    && self.hides_implicit_runtime(file, head, position, work)
                {
                    return None;
                }
                parts.iter().map(|part| (*part).to_owned()).collect()
            }
            Binding::Blocked => return None,
        };
        self.undeclared_root(file, position, spelled, work)
    }

    fn undeclared_root(
        &self,
        file: &File<'source>,
        position: u64,
        path: Vec<String>,
        work: &mut Work,
    ) -> Option<Vec<String>> {
        let head = path.first()?;
        if RustKeyword::Crate.matches(head.as_str())
            || RustKeyword::SelfValue.matches(head.as_str())
            || RustKeyword::Super.matches(head.as_str())
            || RustKeyword::SelfType.matches(head.as_str())
        {
            return None;
        }
        let module = self.module(file, position, work)?;
        for base in [module, module.get(..1)?] {
            let mut prefix = base.to_vec();
            prefix.push(head.clone());
            if self.states(TableName::Modules, &prefix)
                || self.base_below(&prefix)
                || self.item_below(TableName::Types, &prefix)
                || self.item_below(TableName::Values, &prefix)
            {
                return None;
            }
        }
        Some(path)
    }

    fn direct_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        let reader = ReadCrate::reader(file);
        let read = |target| (target, reader);
        let name = file.text(call.callee_range)?;
        let position = call.range.start;
        let (module, inline_scope) = self.module_with_scope(file, position, work)?;
        let binding = match file.binding(name, position, is_value_binding, work) {
            Binding::Found(binding) if self.module(file, binding.name.start, work)? == module => {
                Some(binding)
            }
            Binding::Found(_) | Binding::Missing => None,
            Binding::Blocked => return None,
        };
        if let Some(binding) = binding {
            if let Some(imported) = self.glob_target(
                file,
                position,
                name,
                Namespace::Value,
                Some(Self::binding_scope(file, binding.scope)),
                work,
            ) {
                return imported
                    .in_crate()
                    .filter(|(target, _)| callable_value(target));
            }

            return match binding.kind {
                StaticBindingKind::Local => Self::local_callable(file, binding.name)
                    .filter(|target| {
                        !file.is_module_item(target.symbol)
                            || inline_scope.or_else(|| {
                                crate::analyzer::module::rust_file_scope(file.document.source)
                            }) == Some(binding.scope)
                    })
                    .map(read),
                StaticBindingKind::RustUse { path } => self
                    .import_in_crate(file, path, work)
                    .filter(|(target, _)| callable_value(target)),
                _ => None,
            };
        }
        let mut path = module.to_vec();
        path.push(name.to_owned());
        if let Some(found) = self.lookup_in_crate(file, position, &path, Namespace::Value, work) {
            return Some(found);
        }
        if let Some(imported) = self.glob_target(file, position, name, Namespace::Value, None, work)
        {
            return imported
                .in_crate()
                .filter(|(target, _)| callable_value(target));
        }
        // A tuple constructor can also be named by an admitted type path.
        if let Some(target) = self.local_type(file, position, name, work).ok()? {
            return (RustSymbolKind::Struct.matches(target.symbol.kind) && self.available(target))
                .then_some(read(target));
        }
        self.lookup_in_crate(file, position, &path, Namespace::Type, work)
            .filter(|(target, _)| RustSymbolKind::Struct.matches(target.symbol.kind))
    }

    fn local_callable(file: &File<'source>, range: ByteRange) -> Option<Target<'source>> {
        let target = file.target_at(range).filter(callable_value)?;
        if file.conditional(target.symbol.item_range) || file.in_impl_or_trait(target.symbol) {
            return None;
        }
        Some(target)
    }

    fn qualified_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
        depth: ReceiverDepth<'_, 'source>,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        let reader = ReadCrate::reader(file);
        let read = |target| (target, reader);
        let written = file.text(call.callee_range)?;
        if let Some(cast) = trait_cast(written, call.callee_range.start, work) {
            return self
                .trait_cast_call(file, call.range.start, &cast, work)
                .map(read);
        }
        let parts = path_segments(written, work)?;
        let position = call.range.start;
        // A struct declared in an enclosing body shadows module items of its name.
        if let [name] = parts.as_slice()
            && let Some(target) = self.local_type(file, position, name, work).ok()?
        {
            return (RustSymbolKind::Struct.matches(target.symbol.kind) && self.available(target))
                .then_some(read(target));
        }
        if let [head, member] = parts.as_slice()
            && RustKeyword::SelfType.matches(head)
            && let Some(owner) = self.structural_self(file, position)
        {
            // An inherent method of the standard library comes before one of a trait.
            if self.standard_associated(file, owner, member, work)? {
                return None;
            }
            return self
                .inherent_method(
                    file,
                    position,
                    (owner, member),
                    ArgumentSite::Enclosing,
                    work,
                )
                .map(read);
        }
        if let [parameter, member] = parts.as_slice()
            && let Binding::Found(binding) =
                file.binding(parameter, position, is_type_binding, work)
            && binding.kind == StaticBindingKind::RustTypeParameter
        {
            return self
                .bound_member(file, position, binding, member, work)
                .map(read);
        }
        let (path, imported) = self.resolved_path_in_crate(file, position, &parts, work)?;
        let ended = |found| ended_through(reader, imported, found);
        if let Some(found) = self.lookup_in_crate(file, position, &path, Namespace::Value, work) {
            return Some(ended(found));
        }
        if let Some(found) = self
            .lookup_in_crate(file, position, &path, Namespace::Type, work)
            .filter(|(target, _)| RustSymbolKind::Struct.matches(target.symbol.kind))
        {
            return Some(ended(found));
        }
        let (member, receiver) = path.split_last()?;
        if let Some((owner, declared)) = self
            .lookup_in_crate(file, position, receiver, Namespace::Type, work)
            .map(ended)
        {
            let site = owner_site(file, call.callee_range, &parts);
            return self
                .inherent_method(file, position, (owner, member), site, work)
                .map(|method| (method, declared));
        }
        self.trait_path_call(file, call, &parts, work, depth)
            .map(read)
    }

    /// `Trait::method(value, ..)` where `Trait` is not a package-local declaration: the
    /// first argument's known owner selects the one implementation of a trait spelled
    /// `Trait` that declares `method` with a `self` receiver. Any other candidate count,
    /// or an unknown argument, leaves the call unresolved. The argument can be the result of
    /// another such call, so it is read with the `depth` left to this one.
    fn trait_path_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        parts: &[&str],
        work: &mut Work,
        depth: ReceiverDepth<'_, 'source>,
    ) -> Option<Target<'source>> {
        let [.., written_trait, member] = parts else {
            return None;
        };
        let (_, argument) = file
            .facts
            .receiver_arguments()
            .iter()
            .find(|(range, _)| *range == call.range)?;
        let argument = reference_operand(file, *argument)?;
        let references::ReceiverOwner::Target(owner, _) =
            self.receiver_owner_at_depth(file, argument, work, depth)?
        else {
            return None;
        };
        let mut owners = vec![owner];
        owners.extend(self.referent(owner));
        owners.extend(
            self.referents
                .values()
                .filter(|(_, referent)| {
                    referent.file.path == owner.file.path
                        && referent.symbol.item_range == owner.symbol.item_range
                })
                .map(|(reference, _)| *reference),
        );
        let mut selected = None;
        for candidate in owners {
            let Some(mut path) = self.key_path(candidate) else {
                continue;
            };
            path.push((*member).to_owned());
            for method in self.methods_at(&path).into_iter().flatten() {
                work.charge();
                let implemented = self
                    .implemented_traits(method)?
                    .filter_map(|edge| {
                        method.target.file.source.get(
                            usize::try_from(edge.target.start).ok()?
                                ..usize::try_from(edge.target.end).ok()?,
                        )
                    })
                    .any(|name| trait_name(name) == Some(*written_trait));
                let receiver = matches!(
                    self_kind(method.target),
                    Some(SelfKind::Value | SelfKind::Shared | SelfKind::Unique)
                );
                if !implemented || !receiver {
                    continue;
                }
                if !self.available(method.target) || selected.replace(method.target).is_some() {
                    return None;
                }
            }
        }
        selected
    }

    /// `<Type as Trait>::member(..)` names the member of the implementation of `Trait` for
    /// `Type`. A type parameter, or a type without a package-local declaration, names the
    /// member `Trait` declares, as `Trait::member` does. A local type names the method of its
    /// one implementation of the written trait whose arguments admit the written ones; a
    /// trait outside the package is matched by its written name, as `trait_path_call` does.
    /// A placeholder or a type parameter of the call site among the written arguments leaves
    /// the call unresolved, since the compiler picks the bound per instantiation, and so does
    /// an implementation of the trait for the type whose arguments admit none of the written
    /// ones. Only when no implementation of the trait for the type declares the member does
    /// the call name the trait's own member, which a default method or a blanket
    /// implementation provides. Several implementations leave the call unresolved.
    fn trait_cast_call(
        &self,
        file: &File<'source>,
        position: u64,
        cast: &TraitCast<'_>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let written_trait = self
            .edge_type_target(file, cast.written_trait, work)
            .filter(|target| RustSymbolKind::Trait.matches(target.symbol.kind));
        let self_type = file.text(cast.self_type)?.trim();
        let parameter = matches!(
            file.binding(self_type, position, is_type_binding, work),
            Binding::Found(binding) if binding.kind == StaticBindingKind::RustTypeParameter
        );
        let owner = if parameter {
            None
        } else {
            self.edge_type_target(file, cast.self_type, work)
                .filter(|owner| {
                    RustSymbolKind::Struct.matches(owner.symbol.kind)
                        || RustSymbolKind::Enum.matches(owner.symbol.kind)
                        || RustSymbolKind::Union.matches(owner.symbol.kind)
                        || structural_owner(*owner)
                })
        };
        let mut selected = None;
        // Whether an implementation of the written trait for the type declares the member,
        // whatever its arguments.
        let mut implemented = false;
        if let Some(owner) = owner {
            let mut path = self.key_path(owner)?;
            path.push(cast.member.to_owned());
            for method in self.methods_at(&path).into_iter().flatten() {
                work.charge();
                let declared = self.source_files.get(method.target.file.path.as_str())?;
                let mut admitted = false;
                for edge in declared.heritage_from(method.implementation.type_path) {
                    if !self.implements_written_trait(
                        (file, cast.written_trait),
                        (declared, edge.target),
                        written_trait,
                        work,
                    )? {
                        continue;
                    }
                    implemented = true;
                    if self.trait_arguments_admitted(
                        (file, cast.written_trait),
                        (declared, edge.target),
                        work,
                    )? {
                        admitted = true;
                    }
                }
                if !admitted {
                    continue;
                }
                if !self.available(method.target) || selected.replace(method.target).is_some() {
                    return None;
                }
            }
        }
        // An implementation of the trait that admits none of the written arguments refuses the
        // call rather than leaving it to the trait's own member.
        if selected.is_some() || implemented {
            return selected;
        }
        self.inherent_method(
            file,
            position,
            (written_trait?, cast.member),
            ArgumentSite::Unknown,
            work,
        )
    }

    /// Whether the trait an implementation header writes at `implemented` is the trait a
    /// call writes at `written`, whatever the arguments of either: the same local
    /// declaration, or, for a trait outside the package, the same final name.
    fn implements_written_trait(
        &self,
        (file, written): (&File<'source>, ByteRange),
        (declared, implemented): (&File<'source>, ByteRange),
        written_trait: Option<Target<'source>>,
        work: &mut Work,
    ) -> Option<bool> {
        Some(match written_trait {
            Some(written_trait) => self
                .edge_type_target(declared, implemented, work)
                .is_some_and(|target| {
                    target.file.path == written_trait.file.path
                        && target.symbol.item_range == written_trait.symbol.item_range
                }),
            None => trait_name(file.text(written)?) == trait_name(declared.text(implemented)?),
        })
    }

    fn inherent_method(
        &self,
        file: &File<'source>,
        position: u64,
        (owner, member): (Target<'source>, &str),
        site: ArgumentSite,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if RustSymbolKind::Trait.matches(owner.symbol.kind) {
            let mut path = self.key_path(owner)?;
            path.push(member.to_owned());
            return self
                .members
                .get(&path)
                .copied()
                .flatten()
                .filter(|target| self.available(*target))?
                .callable();
        }
        if !(RustSymbolKind::Struct.matches(owner.symbol.kind)
            || RustSymbolKind::Enum.matches(owner.symbol.kind)
            || RustSymbolKind::Union.matches(owner.symbol.kind)
            || structural_owner(owner))
        {
            return None;
        }
        let mut path = self.key_path(owner)?;
        path.push(member.to_owned());
        let candidates = self.methods_at(&path)?;
        let mut inherent = Vec::new();
        let mut implemented = Vec::new();
        for method in candidates {
            work.charge();
            if !self.available(method.target) {
                return None;
            }
            if self.implemented_traits(method)?.next().is_none() {
                inherent.push(*method);
            } else {
                implemented.push(*method);
            }
        }
        // Inherent methods take precedence.
        let target = match (inherent.as_slice(), implemented.as_slice()) {
            ([method], _) | ([], [method]) => method.target,
            ([], methods) => receivers::enclosing_method(file, position, methods)?.target,
            (methods, _) if methods.len() > 1 => {
                self.method_for_arguments((file, position, site), methods, work)?
                    .target
            }
            _ => return None,
        };
        (target.symbol.visibility.as_deref() == Some(RustKeyword::Pub.as_str())
            || self.declaration_visible(file, position, target, work)
            || target.symbol.visibility.is_none())
        .then_some(target)
    }

    fn declaration_visible(
        &self,
        file: &File<'source>,
        position: u64,
        target: Target<'source>,
        work: &mut Work,
    ) -> bool {
        let Some(source) = self.module(file, position, work) else {
            return false;
        };
        let Some(declared) = self.module_at(
            target.file.path.as_str(),
            target.symbol.item_range.start,
            work,
        ) else {
            return false;
        };
        namespace_visible(source, declared, target.symbol.visibility.as_deref())
    }

    fn lookup(
        &self,
        file: &File<'source>,
        position: u64,
        path: &[String],
        namespace: Namespace,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        self.lookup_in_crate(file, position, path, namespace, work)
            .map(|(target, _)| target)
    }

    /// The one declaration a namespace has at `path`.
    fn declared(&self, namespace: Namespace, path: &[String]) -> Option<Target<'source>> {
        match namespace {
            Namespace::Type => self.item(TableName::Types, path).target(),
            Namespace::Value => self.item(TableName::Values, path).target(),
            Namespace::ConstantOrStatic => {
                self.stated(TableName::ConstantsAndStatics, path).target()
            }
        }
    }

    /// Whether any declaration claims `path` in a namespace.
    fn claimed(&self, namespace: Namespace, path: &[String]) -> bool {
        match namespace {
            Namespace::Type => self.has_item(TableName::Types, path),
            Namespace::Value => self.has_item(TableName::Values, path),
            Namespace::ConstantOrStatic => self.states(TableName::ConstantsAndStatics, path),
        }
    }

    /// The declaration at `path`, with the crate the path ends in: the reader's, or the
    /// crate a `use` binding on the way names under another crate key.
    fn lookup_in_crate(
        &self,
        file: &File<'source>,
        position: u64,
        path: &[String],
        namespace: Namespace,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        let written = path;
        // A `use` binding of a module names its target there. Without a declaration or an
        // alias at the path, a visible binding (a private import of an ancestor module, too)
        // is followed to its target; a cycle of bindings resolves nothing.
        let mut path = std::borrow::Cow::Borrowed(path);
        let mut followed = BTreeSet::new();
        let mut binding_module = None;
        while let Some(export) = self.imports.named.get(path.as_ref()) {
            let export = export.as_ref()?;
            if !namespace_visible(
                self.module(file, position, work)?,
                &export.module,
                export.visibility.as_deref(),
            ) {
                return None;
            }
            if self.claimed(namespace, path.as_ref()) {
                break;
            }
            if !followed.insert(path.to_vec()) {
                return None;
            }
            binding_module = Some(&export.module);
            path = std::borrow::Cow::Owned(export.target.clone());
        }
        let target = self
            .declared(namespace, path.as_ref())
            .filter(|target| self.available(*target))?;
        // Through a binding, the item needs to be visible where the last binding names it;
        // the modules on its own path need not be visible from the source, but each must be
        // admitted.
        match binding_module {
            Some(module) => {
                let declared = declaration_namespace(&path, target)?;
                let ended = match path.first() {
                    Some(key) if written.first() != Some(key) => self.keyed_crate(target, key),
                    _ => ReadCrate::reader(file),
                };
                ((1..=declared.len()).all(|length| !self.module_unavailable(&declared[..length]))
                    && namespace_visible(module, declared, target.symbol.visibility.as_deref()))
                .then_some((target, ended))
            }
            None => self
                .accessible(file, position, &path, target, work)
                .then_some((target, ReadCrate::reader(file))),
        }
    }

    /// The methods at `path`. Its readers go on to the implementation headers and the
    /// facts of the declaring files.
    fn methods_at(&self, path: &[String]) -> Option<&Vec<Method<'source>>> {
        let methods = self.methods.get(path)?;
        for method in methods {
            record_declarations(method.target.file.path.as_str());
        }
        Some(methods)
    }

    /// The traits written on the header of the implementation `method` belongs to; none for
    /// an inherent one.
    fn implemented_traits(
        &self,
        method: &Method<'source>,
    ) -> Option<impl Iterator<Item = &'source rift_syntax::HeritageEdge>> {
        let declaring = self.source_files.get(method.target.file.path.as_str())?;
        Some(declaring.heritage_from(method.implementation.type_path))
    }

    fn available(&self, target: Target<'source>) -> bool {
        let path = target.file.path.as_str();
        if is_rust_module(target) {
            record_module(path, target.symbol);
        } else {
            record_declarations(path);
        }
        !self.left_open(target)
    }

    fn accessible(
        &self,
        file: &File<'source>,
        position: u64,
        path: &[String],
        target: Target<'source>,
        work: &mut Work,
    ) -> bool {
        let Some(target_namespace) = declaration_namespace(path, target) else {
            return false;
        };
        let Some(source) = self.module(file, position, work) else {
            return false;
        };
        if !self.module_path_visible(source, target_namespace) {
            return false;
        }
        let visibility = target.symbol.visibility.as_deref();
        let within_crate = source.first() == target_namespace.first();
        let restricted = match visibility {
            Some(text) if RustKeyword::PubCrate.matches(text) => within_crate,
            Some(text) if RustKeyword::PubSuper.matches(text) => target_namespace
                .split_last()
                .is_some_and(|(_, parent)| source.starts_with(parent)),
            Some(text)
                if RustKeyword::PubSelf.matches(text) || RustKeyword::Private.matches(text) =>
            {
                source.starts_with(target_namespace)
            }
            Some(visibility) if visibility.starts_with(RustKeyword::PubIn.as_str()) => {
                namespace_visible(source, target_namespace, Some(visibility))
            }
            _ => false,
        };
        visibility == Some(RustKeyword::Pub.as_str())
            || restricted
            || source == target_namespace
            || (target.symbol.kinds.contains(&SymbolKind::Callable)
                && self.methods.contains_key(path)
                && target_namespace
                    .split_last()
                    .is_some_and(|(_, module)| source == module))
    }

    fn module_path_visible(&self, source: &[String], target_namespace: &[String]) -> bool {
        for length in 1..=target_namespace.len() {
            let module = &target_namespace[..length];
            if self.module_unavailable(module) {
                return false;
            }
            let visible = match self.stated(TableName::Modules, module) {
                Stated::Missing => true,
                Stated::Ambiguous => false,
                Stated::Declared(target) => namespace_visible(
                    source,
                    &module[..length - 1],
                    target.symbol.visibility.as_deref(),
                ),
            };
            if !visible {
                return false;
            }
        }
        true
    }

    fn resolved_path(
        &self,
        file: &File<'source>,
        position: u64,
        parts: &[&str],
        work: &mut Work,
    ) -> Option<Vec<String>> {
        self.resolved_path_in_crate(file, position, parts, work)
            .map(|(path, _)| path)
    }

    /// The qualified path a written path names, with the crate a glob import of its head
    /// ends in: such a path starts at the declaration the glob selects, under the crate
    /// key of that declaration's file.
    fn resolved_path_in_crate(
        &self,
        file: &File<'source>,
        position: u64,
        parts: &[&str],
        work: &mut Work,
    ) -> Option<(Vec<String>, Option<ReadCrate<'source>>)> {
        let read = |path| Some((path, None));
        let (head, tail) = parts.split_first()?;
        if RustKeyword::SelfType.matches(head) {
            if let Some(owner) = self.structural_self(file, position) {
                let mut path = self.key_path(owner)?;
                path.extend(tail.iter().map(|part| (*part).to_owned()));
                return read(path);
            }
            let Some(implementation) = enclosing_inherent_impl(file, position) else {
                let member = file.enclosing_callable(ByteRange {
                    start: position,
                    end: position,
                })?;
                let owner = file.qualified_target(member.symbol.container.as_deref()?)?;
                if !RustSymbolKind::Trait.matches(owner.symbol.kind) {
                    return None;
                }
                let mut path = self.key_path(owner)?;
                path.extend(tail.iter().map(|part| (*part).to_owned()));
                return read(path);
            };
            let parts = path_segments(file.text(implementation.type_path)?, work)?;
            if parts.first() == Some(&RustKeyword::SelfType.as_str()) {
                return None;
            }
            let (mut path, imported) =
                self.resolved_path_in_crate(file, implementation.type_path.start, &parts, work)?;
            path.extend(tail.iter().map(|part| (*part).to_owned()));
            return Some((path, imported));
        }
        if RustKeyword::Crate.matches(head)
            || RustKeyword::SelfValue.matches(head)
            || RustKeyword::Super.matches(head)
        {
            return self
                .absolute_path(file, position, parts, work)
                .and_then(read);
        }
        let binding = file.binding(head, position, is_type_binding, work);
        let module = self.module(file, position, work)?;
        let mut local = module.to_vec();
        local.push((*head).to_owned());
        if let Some(target) = self.item(TableName::Types, &local).target()
            && self.key_path(target).as_deref() == Some(local.as_slice())
            && let Binding::Found(imported) = binding
        {
            let namespace = self.file_module_paths(file)?;
            let scope = namespace
                .inline
                .iter()
                .find(|inline| inline.path.as_slice() == module)
                .map_or(
                    crate::analyzer::module::rust_file_scope(file.document.source)?,
                    |inline| inline.body,
                );
            if imported.scope == scope {
                return None;
            }
            if imported.scope.encloses(scope) {
                local.extend(tail.iter().map(|part| (*part).to_owned()));
                return read(local);
            }
        }
        match binding {
            Binding::Found(binding) => match binding.kind {
                StaticBindingKind::RustUse { path } => {
                    if file.conditional(path) {
                        return None;
                    }
                    let imported = file.use_parts(path, work)?;
                    let imported = imported.iter().map(String::as_str).collect::<Vec<_>>();
                    let mut prefix = self.absolute_path(file, path.start, &imported, work)?;
                    prefix.extend(tail.iter().map(|part| (*part).to_owned()));
                    read(prefix)
                }
                _ => None,
            },
            Binding::Missing => {
                let mut path = self.module(file, position, work)?.to_vec();
                path.extend(parts.iter().map(|part| (*part).to_owned()));
                if !self.has_item(TableName::Types, &path)
                    && !self.has_item(TableName::Values, &path)
                    && let Some((target, ended)) = self
                        .glob_target(file, position, head, Namespace::Type, None, work)
                        .and_then(GlobTarget::in_crate)
                {
                    let mut path = self.key_path(target)?;
                    path.extend(tail.iter().map(|part| (*part).to_owned()));
                    return Some((path, Some(ended)));
                }
                read(path)
            }
            Binding::Blocked => None,
        }
    }

    fn structural_self(&self, file: &File<'source>, position: u64) -> Option<Target<'source>> {
        let implementation = enclosing_inherent_impl(file, position)?;
        file.target_at(implementation.type_path)
            .filter(|target| structural_owner(*target) && self.available(*target))
    }

    fn absolute_path(
        &self,
        file: &File<'source>,
        position: u64,
        parts: &[&str],
        work: &mut Work,
    ) -> Option<Vec<String>> {
        let module = self.module(file, position, work)?;
        let (head, tail) = parts.split_first()?;
        let (base, tail) = match *head {
            text if RustKeyword::Crate.matches(text) => (module.get(..1)?, tail),
            text if RustKeyword::SelfValue.matches(text) => (module, tail),
            text if RustKeyword::Super.matches(text) => {
                let supers = parts
                    .iter()
                    .take_while(|part| RustKeyword::Super.matches(part))
                    .count();
                let depth = module.len().checked_sub(supers)?;
                if depth == 0 {
                    return None;
                }
                (module.get(..depth)?, parts.get(supers..)?)
            }
            _ => (module, parts),
        };
        let mut path = base.to_vec();
        path.extend(tail.iter().map(|part| (*part).to_owned()));
        Some(path)
    }

    fn glob_target(
        &self,
        file: &File<'source>,
        position: u64,
        name: &str,
        namespace: Namespace,
        outer: Option<rift_syntax::ScopeRange>,
        work: &mut Work,
    ) -> Option<GlobTarget<'source>> {
        let imports = self.imports.globs.get(file.document.path.as_str())?;
        let module = self.module(file, position, work)?;
        let mut selected: Option<(rift_syntax::ScopeRange, GlobTarget<'source>)> = None;
        for &place in imports {
            work.charge();
            let Some(imported) = file.facts.rust_uses().get(place) else {
                continue;
            };
            let scope = imported.scope;
            if !scope.contains(position)
                || outer.is_some_and(|outer| scope == outer || !outer.encloses_scope(scope))
                || selected.is_some_and(|(previous, _)| {
                    previous != scope && scope.encloses_scope(previous)
                })
                || self.module(file, imported.range.start, work)? != module
            {
                continue;
            }
            let parts = file.use_parts(imported.range, work)?;
            let parts = parts.iter().map(String::as_str).collect::<Vec<_>>();
            let Some(mut path) = self.absolute_path(file, imported.range.start, &parts, work)
            else {
                continue;
            };
            path.push(name.to_owned());
            let Some((target, ended)) =
                self.lookup_in_crate(file, position, &path, namespace, work)
            else {
                continue;
            };
            let target = match selected {
                Some((previous, selected))
                    if previous == scope
                        && selected
                            .target()
                            .is_none_or(|previous| !same_declaration(previous, target)) =>
                {
                    GlobTarget::Ambiguous
                }
                _ => GlobTarget::Resolved(target, ended),
            };
            selected = Some((scope, target));
        }
        selected.map(|(_, target)| target)
    }

    /// The static scope of a binding scope: the file scope when it spans the whole file.
    fn binding_scope(file: &File<'_>, scope: ByteRange) -> rift_syntax::ScopeRange {
        if crate::analyzer::module::rust_file_scope(file.document.source) == Some(scope) {
            rift_syntax::ScopeRange::File
        } else {
            rift_syntax::ScopeRange::Inner(scope)
        }
    }

    /// A declaration's qualified path under its file's own crate key.
    fn key_path(&self, target: Target<'source>) -> Option<Vec<String>> {
        keyed_path(&self.crate_keys, target)
    }

    fn module(&self, file: &File<'source>, position: u64, work: &mut Work) -> Option<&[String]> {
        self.module_with_scope(file, position, work)
            .map(|(path, _)| path)
    }

    fn module_at(&self, file: &str, position: u64, work: &mut Work) -> Option<&[String]> {
        record_declarations(file);
        let scope = self.own_modules(file)?;
        self.module_in(scope, position, work).map(|(path, _)| path)
    }

    /// The module paths of `file` in the crate it is read in: a shared placement's own,
    /// the crate context the file was opened in, or its own crate's.
    fn file_module_paths(&self, file: &File<'source>) -> Option<&FileModulePaths> {
        let document = file.document;
        let path = document.path.as_str();
        if let Some(context) = file.rust_crate_context {
            return self.context_modules(path).get(context);
        }
        document
            .placement
            .module()
            .and_then(|module| self.shared_files.get(&(path, module)))
            .or_else(|| self.own_modules(path))
    }

    /// The number of other crates whose module tree declares the file at `path`.
    pub(super) fn crate_context_count(&self, path: &str) -> usize {
        self.stated.contexts(path)
    }

    /// In how many other crates a step reads the file at `path`.
    fn crate_contexts_of(&self, path: &str) -> usize {
        let contexts = self.context_modules(path).len();
        if contexts == 0 {
            return 0;
        }
        self.crate_keys
            .get(path)
            .filter(|keys| keys.len() > 1)
            .map_or(0, |_| contexts)
    }

    /// The files other crates' module trees declare as well.
    pub(super) fn crate_context_files(&self) -> impl Iterator<Item = &'source str> + '_ {
        self.crate_keys
            .prepared_rows()
            .iter()
            .filter(|(path, keys)| keys.len() > 1 && self.stated.contexts(path) > 0)
            .map(|(&path, _)| path)
    }

    fn module_scope(
        &self,
        file: &File<'source>,
        position: u64,
        work: &mut Work,
    ) -> Option<ByteRange> {
        let (_, inline) = self.module_with_scope(file, position, work)?;
        inline.or_else(|| crate::analyzer::module::rust_file_scope(file.document.source))
    }

    fn module_with_scope(
        &self,
        file: &File<'source>,
        position: u64,
        work: &mut Work,
    ) -> Option<(&[String], Option<ByteRange>)> {
        self.module_in(self.file_module_paths(file)?, position, work)
    }

    fn module_in<'scope>(
        &self,
        namespace: &'scope FileModulePaths,
        position: u64,
        work: &mut Work,
    ) -> Option<(&'scope [String], Option<ByteRange>)> {
        let mut path = namespace.base.as_slice();
        let mut scope = None;
        let crate_name = path.first()?;
        if self
            .single_roots
            .get(crate_name)
            .is_some_and(|single| !single.0)
        {
            return None;
        }
        for inline in &namespace.inline {
            work.charge();
            if inline.path.len() > path.len() && inline.body.contains(position) {
                path = &inline.path;
                scope = Some(inline.body);
            }
        }
        for length in 1..=path.len() {
            if self.module_unavailable(&path[..length]) {
                return None;
            }
        }
        Some((path, scope))
    }

    fn module_unavailable(&self, path: &[String]) -> bool {
        self.states(TableName::ConditionalModules, path)
            || self.states(TableName::InactiveModules, path)
                && !self.has_item(TableName::Types, path)
    }
}

/// The `use` leaves of one file, found by the range each one is written at.
///
/// A file can hold any number of them, and each is looked up several times.
#[derive(Default)]
pub(super) struct RustImports<'source> {
    by_range: BTreeMap<ByteRange, RustImport<'source>>,
    /// The scopes glob imports apply in.
    globs: Vec<rift_syntax::ScopeRange>,
}

struct RustImport<'source> {
    written: &'source rift_syntax::StaticRustUse,
    /// The name the import binds; a glob import binds none.
    binding: Option<&'source rift_syntax::StaticBinding>,
}

impl<'source> RustImports<'source> {
    fn new(facts: &'source rift_syntax::StaticFacts) -> Self {
        let mut imports = Self::default();
        if facts.rust_uses().is_empty() {
            return imports;
        }
        for written in facts.rust_uses() {
            if written.glob {
                imports.globs.push(written.scope);
            }
            imports.by_range.entry(written.range).or_insert(RustImport {
                written,
                binding: None,
            });
        }
        for binding in facts.bindings() {
            if let StaticBindingKind::RustUse { path } = binding.kind
                && let Some(import) = imports.by_range.get_mut(&path)
            {
                import.binding.get_or_insert(binding);
            }
        }
        imports
    }

    /// The import written at `range`.
    fn at(&self, range: ByteRange) -> Option<&'source rift_syntax::StaticRustUse> {
        self.by_range.get(&range).map(|import| import.written)
    }

    /// The binding of the import written at `range`.
    fn binding(&self, range: ByteRange) -> Option<&'source rift_syntax::StaticBinding> {
        self.by_range.get(&range)?.binding
    }

    /// Whether a glob import applies at `position`.
    fn glob_applies(&self, position: u64) -> bool {
        self.globs.iter().any(|scope| scope.contains(position))
    }
}

impl File<'_> {
    fn use_parts(&self, range: ByteRange, work: &mut Work) -> Option<Vec<String>> {
        let mut parts = Vec::new();
        work.charge();
        if let Some(imported) = self.rust_imports().at(range) {
            for &range in &imported.path {
                work.charge();
                parts.extend(
                    path_segments(self.text(range)?, work)?
                        .into_iter()
                        .map(str::to_owned),
                );
            }
            if parts
                .last()
                .is_some_and(|part| RustKeyword::SelfValue.matches(part))
            {
                parts.pop();
            }
            return Some(parts);
        }
        Some(
            path_segments(self.text(range)?, work)?
                .into_iter()
                .map(str::to_owned)
                .collect(),
        )
    }

    pub(super) fn conditional(&self, range: ByteRange) -> bool {
        if self.is_unconditional() {
            return false;
        }
        self.conditions
            .any(range.start, |admitted| admitted != Some(true))
    }

    pub(super) fn inactive(&self, range: ByteRange) -> bool {
        if self.is_unconditional() {
            return false;
        }
        self.conditions
            .any(range.start, |admitted| admitted == Some(false))
    }

    fn in_impl_or_trait(&self, symbol: &SyntaxSymbol) -> bool {
        let Some(container) = symbol.container.as_deref() else {
            return false;
        };
        let Some(target) = self
            .parent_callable(symbol)
            .or_else(|| self.qualified_target(container))
        else {
            // An impl through an alias can lack a physical declaration in this unit.
            return true;
        };
        // Named closures own physical callable bodies just like function items.
        !(RustSymbolKind::Module.matches(target.symbol.kind)
            || (target.symbol.kinds.contains(&SymbolKind::Callable)
                && target
                    .symbol
                    .body_range
                    .is_some_and(|body| body.encloses(symbol.item_range))))
    }

    fn is_module_item(&self, symbol: &SyntaxSymbol) -> bool {
        symbol.container.as_deref().is_none_or(|container| {
            self.qualified_target(container)
                .is_some_and(|target| RustSymbolKind::Module.matches(target.symbol.kind))
        })
    }
}

/// Where a qualified call `Owner::member` writes the arguments of its owner.
///
/// Locating the owner segment is pointer arithmetic on the written callee; a callee it
/// cannot place gives no arguments, so the call still resolves when one method applies.
fn owner_site(file: &File<'_>, callee: ByteRange, parts: &[&str]) -> ArgumentSite {
    let Some(owner) = parts
        .len()
        .checked_sub(2)
        .and_then(|index| parts.get(index))
    else {
        return ArgumentSite::Unknown;
    };
    if RustKeyword::SelfType.matches(owner) {
        return ArgumentSite::Enclosing;
    }
    let range = file.text(callee).and_then(|written| {
        let offset = written.as_bytes().subslice_range(owner.as_bytes())?;
        Some(ByteRange {
            start: callee
                .start
                .checked_add(u64::try_from(offset.start).ok()?)?,
            end: callee.start.checked_add(u64::try_from(offset.end).ok()?)?,
        })
    });
    range.map_or(ArgumentSite::Unknown, ArgumentSite::Owner)
}

/// The innermost inherent implementation whose range contains `position`.
pub(super) fn enclosing_inherent_impl<'source>(
    file: &File<'source>,
    position: u64,
) -> Option<&'source rift_syntax::StaticInherentImpl> {
    let end = position.checked_add(1)?;
    let &place = file.implementations().resolve(position, end)?;
    file.facts.inherent_impls().get(place)
}

/// The implementation `symbol` is a member of.
pub(super) fn inherent_member<'source>(
    file: &File<'source>,
    symbol: &SyntaxSymbol,
) -> Option<&'source rift_syntax::StaticInherentImpl> {
    let container = symbol.container.as_deref()?;
    file.first_implementation_around(symbol.item_range, |implementation| {
        file.target_at(implementation.type_path)
            .is_some_and(|target| {
                RustSymbolKind::Impl.matches(target.symbol.kind)
                    && target.symbol.qualified_name == container
            })
    })
}

#[cfg(test)]
thread_local! {
    /// How many implementations this thread looked at in
    /// [`File::first_implementation_around`].
    pub(super) static IMPLEMENTATIONS_READ: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

impl<'source> File<'source> {
    fn rust_imports(&self) -> &RustImports<'source> {
        self.rust_imports
            .get_or_init(|| RustImports::new(self.facts))
    }

    fn implementations(&self) -> &crate::EnclosingDefinitions<usize> {
        self.implementations.get_or_init(|| {
            let implementations = self.facts.inherent_impls().iter().enumerate();
            crate::EnclosingDefinitions::new(implementations.map(|(place, implementation)| {
                (implementation.range.start, implementation.range.end, place)
            }))
        })
    }

    /// The heritage edges of the declaration whose name or type path is at `from`, in the
    /// order of the file.
    pub(super) fn heritage_from(
        &self,
        from: ByteRange,
    ) -> impl Iterator<Item = &'source rift_syntax::HeritageEdge> {
        let edges = self.facts.heritage_edges();
        let places = self.heritage.get_or_init(|| {
            let mut places: Vec<_> = (0..edges.len()).collect();
            places.sort_by_key(|&place| edges.get(place).map(|edge| edge.from));
            places
        });
        let before = |&place: &usize| edges.get(place).is_some_and(|edge| edge.from < from);
        places
            .iter()
            .skip(places.partition_point(before))
            .filter_map(move |&place| edges.get(place))
            .take_while(move |edge| edge.from == from)
    }

    /// The first implementation of the file that encloses `range` and that `accepts`
    /// takes. Implementations nest or stay apart, so this looks only at those around the
    /// range, as many as they nest deep.
    fn first_implementation_around(
        &self,
        range: ByteRange,
        accepts: impl Fn(&rift_syntax::StaticInherentImpl) -> bool,
    ) -> Option<&'source rift_syntax::StaticInherentImpl> {
        let implementations = self.facts.inherent_impls();
        let accepts = |implementation: &rift_syntax::StaticInherentImpl| {
            #[cfg(test)]
            IMPLEMENTATIONS_READ.set(IMPLEMENTATIONS_READ.get() + 1);
            accepts(implementation)
        };
        match self.implementations().containing(range.start, range.end) {
            Some(around) => {
                let accepted = around
                    .copied()
                    .filter(|&place| implementations.get(place).is_some_and(accepts));
                implementations.get(accepted.min()?)
            }
            None => implementations
                .iter()
                .find(|&held| held.range.encloses(range) && accepts(held)),
        }
    }
}

/// Adds a method to the candidates at one path. A file several crates declare lists each
/// method once per crate key, and the paths of its own types meet under the file's own key.
fn push_method<'source>(methods: &mut Vec<Method<'source>>, method: Method<'source>) {
    if !methods.iter().any(|other| {
        std::ptr::eq(other.target.symbol, method.target.symbol)
            && std::ptr::eq(other.target.file, method.target.file)
    }) {
        methods.push(method);
    }
}

/// A declaration's qualified path under its file's own crate key: the address path, with
/// the crate name of a target that shares its name with another crate replaced by its key.
fn keyed_path(keys: &Table<&str, Vec<String>>, target: Target<'_>) -> Option<Vec<String>> {
    let mut path = target.admitted_path()?;
    if let (Some(keys), Some(first)) = (keys.get(target.file.path.as_str()), path.first_mut())
        && keys[0]
            .strip_prefix(first.as_str())
            .is_some_and(|rest| rest.starts_with('@'))
    {
        first.clone_from(&keys[0]);
    }
    Some(path)
}

/// Whether two lookups found the same declaration. Declarations of two files are never the
/// same, though both files can write the same text at the same place.
fn same_declaration(first: Target<'_>, second: Target<'_>) -> bool {
    first.file.path == second.file.path && first.symbol == second.symbol
}

/// The final segment of a written trait path, without generic arguments.
fn trait_name(written: &str) -> Option<&str> {
    let path = written.split('<').next()?.trim();
    Some(path.rsplit("::").next()?.trim())
}

/// The operand of `&value`, `&mut value` or a parenthesized value, else the range itself.
fn reference_operand(file: &File<'_>, mut range: ByteRange) -> Option<ByteRange> {
    // Each step removes at least one byte of the bounded argument text.
    loop {
        let text = file.text(range)?;
        let (start, end) = if let Some(rest) = text.strip_prefix('&') {
            let rest = rest.trim_start();
            let rest = rest
                .strip_prefix(RustKeyword::Mut.as_str())
                .filter(|after| after.starts_with(char::is_whitespace))
                .unwrap_or(rest)
                .trim_start();
            (text.len() - rest.len(), text.len())
        } else if let Some(inner) = text
            .strip_prefix('(')
            .and_then(|text| text.strip_suffix(')'))
        {
            let leading = inner.len() - inner.trim_start().len();
            let trailing = inner.len() - inner.trim_end().len();
            (1 + leading, text.len() - 1 - trailing)
        } else {
            return Some(range);
        };
        if start >= end {
            return None;
        }
        range = ByteRange {
            start: range.start.checked_add(u64::try_from(start).ok()?)?,
            end: range.start.checked_add(u64::try_from(end).ok()?)?,
        };
    }
}

/// How a method takes its receiver.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SelfKind {
    /// `self` or `mut self`.
    Value,
    /// `&self`, with or without a lifetime.
    Shared,
    /// `&mut self`, with or without a lifetime.
    Unique,
    /// A typed receiver such as `self: Box<Self>`, or an unrecognized form.
    Other,
    /// No `self` parameter: not callable with method syntax.
    Absent,
}

/// The receiver form written on a method's `self` parameter.
fn self_kind(method: Target<'_>) -> Option<SelfKind> {
    record_declarations(method.file.path.as_str());
    let source = method.file.source;
    let facts = method.file.facts.static_facts()?;
    let Some(binding) = facts.bindings().iter().find(|binding| {
        matches!(binding.kind, StaticBindingKind::RustReceiver { .. })
            && method.symbol.item_range.encloses(binding.scope)
            && references::source_text(source, binding.name)
                == Some(RustKeyword::SelfValue.as_str())
    }) else {
        return Some(SelfKind::Absent);
    };
    receiver_form(source, binding)
}

/// The form of one `self` parameter.
fn receiver_form(source: &str, binding: &rift_syntax::StaticBinding) -> Option<SelfKind> {
    let start = usize::try_from(binding.scope.start).ok()?;
    let name = usize::try_from(binding.name.start).ok()?;
    let end = usize::try_from(binding.name.end).ok()?;
    let before = source.get(start..name)?;
    let parameter = before.rsplit_once('(')?.1.trim();
    let after = source.get(end..)?.trim_start();
    if after.starts_with(':') {
        return Some(SelfKind::Other);
    }
    let (references, rest) = receivers::split_references(parameter);
    Some(match (references.as_slice(), rest) {
        ([], modifier) if modifier.is_empty() || RustKeyword::Mut.matches(modifier) => {
            SelfKind::Value
        }
        ([receivers::Reference::Shared], "") => SelfKind::Shared,
        ([receivers::Reference::Unique], "") => SelfKind::Unique,
        _ => SelfKind::Other,
    })
}

fn callable_value(target: &Target<'_>) -> bool {
    target.symbol.kinds.contains(&SymbolKind::Callable)
        || (RustSymbolKind::Struct.matches(target.symbol.kind)
            || RustSymbolKind::Variant.matches(target.symbol.kind))
}

fn structural_owner(target: Target<'_>) -> bool {
    target.symbol.is_rust_structural_impl()
}

fn insert<T>(index: &mut Table<Vec<String>, Option<T>>, path: Vec<String>, target: T) {
    index
        .entry(path)
        .and_modify(|entry| *entry = None)
        .or_insert(Some(target));
}

/// The segments of a written path. Generic arguments (`Holder::<A>::new`, `Holder<A>`) and
/// a qualified self type without a trait (`<Holder<A>>::new`) name the same declarations
/// as the plain path; a path through `<T as Trait>` or any other shape gives none;
/// `trait_cast` reads a call written through `<T as Trait>`.
fn path_segments<'text>(source: &'text str, work: &mut Work) -> Option<Vec<&'text str>> {
    let mut rest = source.trim();
    let mut path = Vec::new();
    if rest.starts_with('<') {
        let end = generic_end(rest, work)?;
        let inner = &rest[1..end];
        if inner
            .split_whitespace()
            .any(|word| RustKeyword::As.matches(word))
        {
            return None;
        }
        path.extend(path_segments(inner, work)?);
        rest = rest[end + 1..].trim_start();
        if rest.is_empty() {
            return Some(path);
        }
        rest = rest.strip_prefix("::")?;
    }
    let bytes = rest.as_bytes();
    let mut depth = 0_usize;
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        work.charge();
        match bytes[index] {
            b'<' => depth = depth.checked_add(1)?,
            b'>' if index == 0 || bytes[index - 1] != b'-' => depth = depth.checked_sub(1)?,
            b':' if depth == 0 && bytes.get(index + 1) == Some(&b':') => {
                push_segment(&mut path, &rest[start..index])?;
                index += 2;
                start = index;
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    if depth != 0 {
        return None;
    }
    push_segment(&mut path, &rest[start..])?;
    (!path.is_empty()).then_some(path)
}

/// A call path through a trait-qualified self type, `<Type as Trait>::member`.
struct TraitCast<'text> {
    /// The written self type.
    self_type: ByteRange,
    /// The written trait, with its arguments.
    written_trait: ByteRange,
    member: &'text str,
}

/// The parts of a call path `<Type as Trait>::member` written from `start`. A path without
/// the `as` keyword at the top level of its qualified self type, or with more than one
/// segment after the qualified self type, gives none.
fn trait_cast<'text>(written: &'text str, start: u64, work: &mut Work) -> Option<TraitCast<'text>> {
    let text = written.trim_start();
    if !text.starts_with('<') {
        return None;
    }
    let end = generic_end(text, work)?;
    let inner = &text[1..end];
    let segments = path_segments(text[end + 1..].trim_start().strip_prefix("::")?, work)?;
    let [member] = segments.as_slice() else {
        return None;
    };
    let bytes = inner.as_bytes();
    let mut depth = 0_usize;
    let mut token_start = None;
    let mut keyword = None;
    for index in 0..=bytes.len() {
        work.charge();
        // The end of the qualified self type closes its last word.
        let byte = bytes.get(index).copied().unwrap_or(b' ');
        // Brackets nest as `references::split_top_level` counts them, so an `as` in an array
        // length stays inside its brackets.
        match byte {
            b'(' | b'[' | b'{' | b'<' => depth = depth.checked_add(1)?,
            b'>' if index > 0 && bytes[index - 1] == b'-' => {}
            b')' | b']' | b'}' | b'>' => depth = depth.checked_sub(1)?,
            _ => {}
        }
        if !byte.is_ascii_whitespace() {
            token_start.get_or_insert(index);
            continue;
        }
        if let Some(begin) = token_start.take()
            && depth == 0
            && RustKeyword::As.matches(&inner[begin..index])
            && keyword.replace((begin, index)).is_some()
        {
            return None;
        }
    }
    let (begin, finish) = keyword?;
    let range = |part: &str| -> Option<ByteRange> {
        let offset = written.as_bytes().subslice_range(part.as_bytes())?;
        Some(ByteRange {
            start: start.checked_add(u64::try_from(offset.start).ok()?)?,
            end: start.checked_add(u64::try_from(offset.end).ok()?)?,
        })
    };
    let self_type = inner[..begin].trim();
    let written_trait = inner[finish..].trim();
    if self_type.is_empty() || written_trait.is_empty() {
        return None;
    }
    Some(TraitCast {
        self_type: range(self_type)?,
        written_trait: range(written_trait)?,
        member,
    })
}

/// Adds one written segment without its generic arguments; a turbofish argument list
/// (`::<A>`) follows a named segment and adds none.
fn push_segment<'text>(path: &mut Vec<&'text str>, part: &'text str) -> Option<()> {
    let part = part.trim();
    let name = match part.find('<') {
        Some(0) => {
            path.last()?;
            return part.ends_with('>').then_some(());
        }
        Some(open) => part.ends_with('>').then(|| part[..open].trim())?,
        None => part,
    };
    let mut characters = name.chars();
    if !characters
        .next()
        .is_some_and(|character| character.is_alphabetic() || character == '_')
        || !characters.all(|character| character.is_alphanumeric() || character == '_')
    {
        return None;
    }
    path.push(name);
    Some(())
}

/// The byte index of the `>` closing the generic group `text` opens with `<`.
fn generic_end(text: &str, work: &mut Work) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0_usize;
    for (index, byte) in bytes.iter().enumerate() {
        work.charge();
        match byte {
            b'<' => depth = depth.checked_add(1)?,
            b'>' if index == 0 || bytes[index - 1] != b'-' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

pub(super) fn is_type_binding(kind: StaticBindingKind) -> bool {
    // Value bindings do not shadow paths in Rust's type namespace.
    matches!(
        kind,
        StaticBindingKind::RustUse { .. } | StaticBindingKind::RustTypeParameter
    )
}

fn is_value_binding(kind: StaticBindingKind) -> bool {
    matches!(
        kind,
        StaticBindingKind::Local
            | StaticBindingKind::Shadow
            | StaticBindingKind::RustUse { .. }
            | StaticBindingKind::RustReceiver { .. }
            | StaticBindingKind::RustValue { .. }
    )
}

/// A variant inherits visibility in its enum's module, rather than in the enum path.
fn declaration_namespace<'path>(
    path: &'path [String],
    target: Target<'_>,
) -> Option<&'path [String]> {
    let (_, namespace) = path.split_last()?;
    if target.symbol.kinds.contains(&SymbolKind::Variant) {
        namespace.split_last().map(|(_, module)| module)
    } else {
        Some(namespace)
    }
}

fn namespace_visible(source: &[String], namespace: &[String], visibility: Option<&str>) -> bool {
    match visibility {
        Some(text) if RustKeyword::Pub.matches(text) => true,
        Some(text) if RustKeyword::PubCrate.matches(text) => source.first() == namespace.first(),
        Some(text) if RustKeyword::PubSuper.matches(text) => namespace
            .split_last()
            .is_some_and(|(_, parent)| source.starts_with(parent)),
        Some(visibility) if visibility.starts_with(RustKeyword::PubIn.as_str()) => {
            let Some(path) = visibility
                .strip_prefix(RustKeyword::PubIn.as_str())
                .and_then(|path| path.strip_suffix(')'))
            else {
                return false;
            };
            let mut parts = path.split("::").map(str::trim).peekable();
            let mut length = match parts.next() {
                Some(text) if RustKeyword::Crate.matches(text) => 1,
                Some(text) if RustKeyword::SelfValue.matches(text) => namespace.len(),
                Some(text) if RustKeyword::Super.matches(text) => {
                    let mut length = namespace.len();
                    loop {
                        if length <= 1 {
                            return false;
                        }
                        length -= 1;
                        if parts.peek() != Some(&RustKeyword::Super.as_str()) {
                            break;
                        }
                        parts.next();
                    }
                    length
                }
                _ => return false,
            };
            // A restricted visibility path must name an ancestor of its declaration.
            for part in parts {
                if namespace.get(length).map(String::as_str) != Some(part) {
                    return false;
                }
                length += 1;
            }
            namespace
                .get(..length)
                .is_some_and(|scope| source.starts_with(scope))
        }
        _ => source.starts_with(namespace),
    }
}

#[cfg(test)]
mod call_admission_tests {
    use super::{Namespaces, Work};
    use rift_syntax::{
        ByteRange, StaticCall, StaticCallee, StaticFacts, StaticFactsParts, SyntaxLimits,
    };

    #[test]
    fn calls_become_visible_for_every_selected_file() {
        let range = ByteRange { start: 0, end: 1 };
        let call = StaticCall {
            range,
            callee_range: range,
            callee: StaticCallee::Direct,
        };
        let facts = StaticFacts::from_parts(
            "x",
            SyntaxLimits::default(),
            StaticFactsParts {
                calls: vec![call; 3],
                ..StaticFactsParts::default()
            },
        )
        .expect("valid static call facts");
        let mut work = Work::new();
        let mut namespaces = Namespaces::default();
        for path in ["a.rs", "z.rs"] {
            namespaces.admit_calls(path, &facts, &mut work);
            assert!(namespaces.calls.contains_key(path));
        }
        assert_eq!(namespaces.calls.len(), 2);
    }
}

#[cfg(test)]
mod trait_cast_tests {
    use rift_syntax::ByteRange;

    use super::{Work, trait_cast};

    #[test]
    fn trait_casts_split_at_the_as_keyword_outside_every_bracket() {
        let mut work = Work::new();
        let written = "<[u8; 4 as usize] as Tr<(u8, u16)>>::m";
        let cast = trait_cast(written, 0, &mut work).expect("a trait cast");
        let text = |range: ByteRange| {
            let start = usize::try_from(range.start).expect("fixture start");
            let end = usize::try_from(range.end).expect("fixture end");
            written.get(start..end)
        };
        assert_eq!(text(cast.self_type), Some("[u8; 4 as usize]"));
        assert_eq!(text(cast.written_trait), Some("Tr<(u8, u16)>"));
        assert_eq!(cast.member, "m");
        assert!(trait_cast("<Item as Tr as Other>::m", 0, &mut work).is_none());
        assert!(trait_cast("<Item>::m", 0, &mut work).is_none());
    }
}
