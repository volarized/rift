//! Resolves Rust paths admitted by the captured crate and module inventory.

mod alias_rows;
mod callable_values;
mod default_methods;
mod deref;
mod edited_bodies;
mod extern_crates;
mod field_sites;
mod file_headers;
mod file_steps;
mod generic_calls;
mod imports;
mod iterated;
mod late;
mod local_crates;
mod macro_calls;
mod trait_objects;
pub(super) use macro_calls::{MacroScopes, admit_macro_imports};
mod member_changes;
mod member_rows;
mod members;
mod module_selection;
mod operators;
mod patterns;
mod pointer_methods;
mod receiver_owners;
mod receivers;
mod reference_owners;
mod references;
mod returns;
pub(super) mod sorted_map;
mod stated_rows;
mod test_build;
pub(super) use test_build::Admissions;
mod trait_implementations;
mod trait_scope;

mod value_reads;
mod value_types;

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

pub(super) use self::receiver_owners::{CallOwners, ReceiverOwners};
use self::receivers::ArgumentSite;
use super::replay::askers::{Form, Stage};
use super::replay::changed_rows::ChangedRows;
use super::replay::is_rust_module;
use super::replay::lookups::{
    Cell, DeclarationKey, Key, Row, Table, TableName, declaration_key, record_declaration,
    record_declarations, record_module,
};
use super::{Binding, File, StaticSource, Target, Work};
use crate::analyzer::module::{CargoTargets, ManifestChanges, RustConfigurations};
pub(super) use alias_rows::AliasRows;
use alias_rows::Items;
pub(super) use edited_bodies::EditedBodies;
pub(super) use file_headers::FileHeaders;
pub(super) use imports::Imports;
pub(super) use late::{RustLate, RustLateInputs, RustLibraryRoot};
pub(super) use local_crates::CrateRows;
pub(super) use member_changes::{WrapperRows, lists_members};
pub(super) use member_rows::Landings;
use member_rows::{EarlierMembers, MemberRows, Reached};
pub(super) use members::FileTypes;
use module_selection::Reselected;
pub(super) use module_selection::{ModuleSelection, conditional_file};
use returns::Opening;
use stated_rows::{
    FileModulePaths, InlineModule, PathKey, Placed, Restated, STATED, Sources, Stated,
};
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
/// state one file each. A pass reads the calls of its own file alone, and the bounds of a
/// declaration it records with [`record_declaration`].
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
    /// The types the declarations of each file name.
    types: Arc<FileTypes>,
    /// Where the members of these types lie, beside the paths the files state them at.
    pub(super) landings: Arc<Landings>,
    /// The form in which the members and methods are read: as the files state them until
    /// the types they belong to are known, then at the paths of these.
    member_stage: Stage,
    calls: BTreeMap<&'source str, StaticCallLookup<'source>>,
    bounds: BTreeMap<(&'source str, ByteRange), Vec<ByteRange>>,
    local_deref: Table<deref::WrapperKey<'source>, Option<deref::Implementation<'source>>>,
    referents: Table<DeclarationKey<'source>, (Target<'source>, Target<'source>)>,
    /// The implementation owners `&T` and `&mut T` of each nominal type `T`, one for each
    /// path their methods lie at.
    reference_owners: Table<DeclarationKey<'source>, Vec<Target<'source>>>,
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
    /// The import paths whose rows can differ from the earlier ones; `None` when any can.
    reached_imports: Option<BTreeSet<PathKey>>,
    /// How many files had their `use` items read in this publication, or are gone.
    pub(super) import_steps: usize,
    /// The rows of the crate tables, for the next publication to compare its own with.
    pub(super) crate_rows: Arc<CrateRows>,
    /// The rows of the wrappers and the reference types, for the same.
    pub(super) wrapper_rows: Arc<WrapperRows>,
    /// Whether a later publication can start from these tables.
    hands_on: bool,
    /// How many files looked these types up in this publication.
    pub(super) member_steps: usize,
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
            types: Arc::default(),
            landings: Arc::default(),
            member_stage: STATED,
            calls: BTreeMap::new(),
            bounds: BTreeMap::new(),
            local_deref: Table::new(TableName::LocalDeref),
            referents: Table::new(TableName::Referents),
            reference_owners: Table::new(TableName::ReferenceOwners),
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
            reached_imports: None,
            import_steps: 0,
            crate_rows: Arc::default(),
            wrapper_rows: Arc::default(),
            hands_on: false,
            member_steps: 0,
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
        .chain(&reselected.projected)
        .chain(&reselected.admission)
        .cloned()
        .collect()
}

/// What an earlier publication with the same configuration and target prepared.
#[derive(Default)]
pub(super) struct PreparedRust<'previous> {
    pub(super) modules: Option<PriorModules<'previous>>,
    pub(super) tables: Option<PriorTables<'previous>>,
    /// Whether a file pass asked for the tables first. The build then stays on its worker:
    /// one that waited for others could take up a pass that waits for these tables.
    pub(super) is_in_pass: bool,
}

impl PreparedRust<'_> {
    /// Whether the files that did not change keep the rows they state, their imports and the
    /// types they name.
    pub(super) fn keeps_files(&self) -> bool {
        let tables = self.tables.as_ref();
        self.modules.is_some()
            && tables
                .is_some_and(|tables| tables.imports.is_some() && tables.member_types.is_some())
    }
}

/// What follows from the stated rows of every Rust file and from what the files write in
/// `use` items, implementation headers, fields and signatures.
#[derive(Default)]
pub(super) struct PriorTables<'previous> {
    pub(super) imports: Option<&'previous Arc<Imports>>,
    pub(super) crates: Option<&'previous Arc<CrateRows>>,
    pub(super) member_types: Option<&'previous Arc<FileTypes>>,
    pub(super) landings: Option<&'previous Arc<Landings>>,
    pub(super) wrappers: Option<&'previous Arc<WrapperRows>>,
    /// The Rust files that differ, but for those of `bodies` and those of which only the
    /// declarations moved that their aliases name.
    pub(super) changed: Vec<ProjectPath>,
    /// The files with an edited body. What they declare moved, and the types of the fields
    /// and callables they declare are read again: an item in the body can state others.
    ///
    /// Only under the same manifests does a file count as one. Other features can admit
    /// other items of a file whose text differs in a body alone.
    pub(super) bodies: EditedBodies,
}

#[derive(Clone, Copy)]
struct Method<'source> {
    target: Target<'source>,
    implementation: &'source rift_syntax::StaticInherentImpl,
    implementation_file: &'source str,
    provided: Option<Target<'source>>,
    conditional: bool,
}

fn path_cells(path: &[String], cells: &mut Vec<Cell>) {
    cells.push(Cell::Count(path.len()));
    cells.extend(path.iter().map(|part| Cell::text(part)));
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

/// The path in the reader's build, and the head a glob already resolved.
type ResolvedPath<'source> = (Vec<String>, Option<(Target<'source>, ReadCrate<'source>)>);

/// A declaration found below a glob-imported head, in the crate that glob import ends in
/// unless the rest of the path leaves the crate `reader` that reads it.
fn ended_through<'source>(
    reader: ReadCrate<'source>,
    imported: Option<(Target<'source>, ReadCrate<'source>)>,
    (target, ended): (Target<'source>, ReadCrate<'source>),
) -> (Target<'source>, ReadCrate<'source>) {
    let ended = match imported {
        Some((_, imported)) if ended == reader => imported,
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

/// What a written type path names, before the members of the implementations are placed.
enum NamedType<'source> {
    /// The type, with the crate the path ends in.
    Item(Target<'source>, ReadCrate<'source>),
    /// No item has this path. An associated type can.
    Member(Vec<String>),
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
            TableName::LocalDeref => &self.local_deref,
            TableName::Referents => &self.referents,
            TableName::ReferenceOwners => &self.reference_owners,
            TableName::Imports => &*self.imports,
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
        let named = self.named_edge_type(file, range, work)?;
        self.named_target(file, named)
    }

    /// What a written type path that can state an edge names.
    fn named_edge_type(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<NamedType<'source>> {
        if file.skip_site(range) || replaced_item_use(file, range) {
            return None;
        }
        self.module(file, range.start, work)?;
        self.named_type(file, range, work)
    }

    /// The type that `named`, written in `file`, stands for, with the crate its path ends in.
    fn named_target(
        &self,
        file: &File<'source>,
        named: NamedType<'source>,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        match named {
            NamedType::Item(target, ended) => Some((target, ended)),
            NamedType::Member(path) => Some((self.member_type(&path)?, ReadCrate::reader(file))),
        }
    }

    /// The types the declarations of each file name; `None` where no later publication
    /// asks for them.
    pub(super) fn held_types(&self) -> Option<&Arc<FileTypes>> {
        self.hands_on.then_some(&self.types)
    }

    /// The associated type at `path`, where no item has the path.
    fn member_type(&self, path: &[String]) -> Option<Target<'source>> {
        self.member_at(path).filter(|target| {
            !self.has_item(TableName::Types, path)
                && target.symbol.kinds.contains(&SymbolKind::Type)
                && self.available(*target)
        })
    }

    fn type_target(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let named = self.named_type(file, range, work)?;
        self.named_target(file, named).map(|(target, _)| target)
    }

    /// What the type path written at `range` names. This asks nothing of the members and
    /// the methods, so the steps that place these can use it.
    fn named_type(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<NamedType<'source>> {
        let reader = ReadCrate::reader(file);
        let read = |target| NamedType::Item(target, reader);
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
        // A public re-export can name a type in a private module. The glob
        // has already checked its visibility at the import.
        if parts.len() == 1
            && let Some((target, ended)) = imported
        {
            return Some(NamedType::Item(target, ended));
        }
        let found = self.lookup_in_crate(file, range.start, &path, Namespace::Type, work);
        Some(match found {
            Some(found) => {
                let (target, ended) = ended_through(reader, imported, found);
                NamedType::Item(target, ended)
            }
            None => NamedType::Member(path),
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
        admitted_binding: &(impl Fn(Target<'source>) -> bool + Sync),
        work: &mut Work,
        previous: PreparedRust<'_>,
    ) -> Option<Self> {
        let mut namespaces = Self {
            source_files: super::replay::Files(Arc::clone(files)),
            ..Self::default()
        };
        let PreparedRust {
            modules,
            tables,
            is_in_pass,
        } = previous;
        let tables = tables.unwrap_or_default();
        let files = files.as_ref();
        let targets = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_targets",
            { Arc::new(crate::analyzer::module::cargo_targets(input, files)) }
        );
        namespaces.cargo_targets = Arc::clone(&targets);
        let configurations = RustConfigurations::new(input);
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
                super::conditional_rust::prepare(files);
                rift_tracing::traced!(
                    component = "analysis",
                    operation = "analysis.static_rust_stated_rows",
                    {
                        let previous = modules
                            .as_ref()
                            .map(|modules| (modules.stated, modules.changed.as_slice()));
                        namespaces.place_shared(
                            files,
                            shared,
                            modules.as_ref().map(|prior| prior.selection.as_ref()),
                        );
                        namespaces.state_rows(
                            files,
                            admitted_binding,
                            work,
                            previous,
                            &configurations,
                        );
                    }
                );
            }
        );
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_crates",
            {
                namespaces.prepare_crates(files, input, &targets, work)?;
            }
        );
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_aliases",
            { namespaces.place_aliases(files, work, modules.as_ref()) }
        );
        let capture = input.namespace().is_local();
        let opening = Opening::new(configurations, admitted_binding);
        let steps = (capture, is_in_pass);
        let earlier = (&tables, modules.as_ref());
        namespaces.prepare_tables(files, work, earlier, (&opening, steps))?;
        namespaces.hands_on = capture;
        // Every test that publishes twice compares these tables with new ones.
        #[cfg(test)]
        if tables.member_types.is_some() {
            namespaces.check_prepared(shared, input, admitted_binding);
        }
        Some(namespaces)
    }

    /// Finds the root of each crate and the local crates each one links.
    fn prepare_crates(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        input: &crate::ModulePlacementInput<'_>,
        targets: &CargoTargets,
        work: &mut Work,
    ) -> Option<()> {
        let roots = self.stated.roots().iter().map(|(name, roots)| {
            let roots = roots
                .iter()
                .filter_map(|path| files.get_key_value(path.as_str()))
                .map(|(&path, _)| path);
            (name.clone(), roots.collect())
        });
        self.crate_roots = local_crates::crate_roots(roots.collect(), work);
        for (name, root) in &self.crate_roots {
            let single = local_crates::SingleRoot(root.is_some());
            self.single_roots.insert(name.clone(), single);
        }
        self.local_crates = local_crates::LocalCrates::from_manifests(
            input,
            &self.crate_roots,
            targets,
            self.crate_keys.prepared_rows(),
            files,
            work,
        )?;
        Some(())
    }

    /// Prepares what reads the finished types and values: the imports first, then the types
    /// each file names, the places of the members, the calls and the bounds. `steps` tells
    /// whether the next publication gets them, and whether a file pass asked for the tables.
    fn prepare_tables(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
        (tables, modules): (&PriorTables<'_>, Option<&PriorModules<'_>>),
        (opening, steps): (&Opening<'_, 'source>, (bool, bool)),
    ) -> Option<()> {
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_crate_rows",
            { self.list_crate_changes(tables) }
        );
        let prepared = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_imports",
            { Imports::prepare(self, tables, (opening, steps), work) }
        )?;
        self.item_stage = Stage::FINISHED;
        self.imports = prepared.imports;
        self.reached_imports = prepared.reached;
        self.import_steps = prepared.ran;
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_changed_rows",
            { self.list_import_changes(tables) }
        );
        let prepared = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_member_types",
            { FileTypes::prepare(self, tables, opening, steps) }
        );
        self.types = prepared.types;
        self.member_steps = prepared.ran;
        work.used = work.used.saturating_add(self.types.used());
        let updated = modules.zip(self.reselected.as_ref());
        let touched = updated.map(|(modules, reselected)| touched(&modules.changed, reselected));
        let rows = tables.member_types.zip(tables.landings);
        let rows = modules.zip(touched.as_ref()).zip(rows);
        let earlier = rows.map(|((modules, touched), (types, landings))| EarlierMembers {
            rows: MemberRows {
                stated: modules.stated,
                types,
                landings,
            },
            touched,
        });
        let mut reached = prepared.reached;
        reached.extend(touched.iter().flatten().cloned());
        let reached = rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_member_rows",
            { self.place_members(earlier, reached) }
        );
        self.member_stage = Stage::FINISHED;
        self.prepare_calls(files, work)?;
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_member_changes",
            { self.list_later_changes(tables, earlier, &reached) }
        );
        Some(())
    }

    /// Lists the rows of the members, of the types of fields and callables, of the wrappers
    /// and of the reference types that differ from the earlier ones.
    fn list_later_changes(
        &mut self,
        tables: &PriorTables<'_>,
        earlier: Option<EarlierMembers<'_>>,
        reached: &Reached,
    ) {
        self.wrapper_rows = Arc::new(WrapperRows::of(self));
        let Some((earlier, wrappers)) = earlier.zip(tables.wrappers) else {
            return;
        };
        let mut rows = std::mem::take(&mut self.changed_rows);
        let changed = Arc::get_mut(&mut rows).expect("no reader of the list yet");
        self.wrapper_rows.list_changes(wrappers, changed);
        self.list_member_changes(earlier, reached, changed);
        // Every test that publishes twice asks for the rows of every file as well.
        #[cfg(test)]
        self.check_member_changes(earlier, reached, changed);
        self.changed_rows = rows;
    }

    /// Lists the rows of the crate tables that differ from the earlier ones, beside the
    /// stated rows and the aliases. The steps of the imports ask for crate roots, so this
    /// comes before them.
    fn list_crate_changes(&mut self, earlier: &PriorTables<'_>) {
        self.crate_rows = Arc::new(CrateRows::of(self));
        if let Some(crates) = earlier.crates {
            let changed = Arc::get_mut(&mut self.changed_rows).expect("no reader of the list yet");
            self.crate_rows.list_changes(crates, changed);
        }
    }

    /// Lists the rows of the imports that differ from the earlier ones.
    fn list_import_changes(&mut self, earlier: &PriorTables<'_>) {
        if let Some(imports) = earlier.imports {
            let changed = Arc::get_mut(&mut self.changed_rows).expect("no reader of the list yet");
            let reached = self.reached_imports.as_ref();
            self.imports.list_changes(imports, reached, changed);
        }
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
        for path in selection.normal_only() {
            if let Some(file) = files.get(path.as_str()) {
                file.rust_placement
                    .get_or_init(|| crate::analyzer::module::RustAdmission {
                        normal: Some(true),
                        test: Some(false),
                    });
            }
        }
        let keys = selection.keys().filter_map(|(path, keys)| {
            let (&path, file) = files.get_key_value(path.as_str())?;
            if keys.first().is_some_and(|key| test_build::is_test(key)) {
                file.rust_placement
                    .get_or_init(|| crate::analyzer::module::RustAdmission {
                        normal: Some(false),
                        test: Some(true),
                    });
            }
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
        configurations: &RustConfigurations<'_>,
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
            Restated::of(
                file,
                placed,
                (keys, selected),
                &self.module_selection,
                admitted,
                configurations,
            )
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
    ) -> Option<CallableReturn<'source>> {
        if let Some(context) = self.callable_context(declared, callable) {
            return self.context_return(callable, context);
        }
        if let Some(module) = self.shared_module(callable) {
            return self.shared_return(callable, module);
        }
        self.own_return(callable)
    }

    /// The module of another placement of its file that `target` is declared at.
    fn shared_module(&self, target: Target<'source>) -> Option<&'source SymbolAddress> {
        let module = target.file.placement.module()?;
        let place = (target.file.path.as_str(), module);
        self.shared_files.contains_key(&place).then_some(module)
    }

    /// Whether what `target` writes is read in the own crate of its file, for a value that
    /// names it in the crate `declared`.
    fn is_read_in_own_crate(&self, declared: ReadCrate<'source>, target: Target<'source>) -> bool {
        self.callable_context(declared, target).is_none() && self.shared_module(target).is_none()
    }

    /// Reads the bounds of the type parameters, the calls and the types that reference
    /// implementations refer to. These go through every Rust file.
    fn prepare_calls(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
    ) -> Option<()> {
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_bounds",
            { self.index_bounds(files, work) }
        )?;
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_calls",
            { self.index_calls(files, work) }
        );
        rift_tracing::traced!(
            component = "analysis",
            operation = "analysis.static_rust_referents",
            { self.index_referents(files, work) }
        )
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

    /// Takes in the calls of every Rust file.
    fn index_calls(&mut self, files: &BTreeMap<&'source str, File<'source>>, work: &mut Work) {
        let files = files.iter();
        for (&path, file) in files.filter(|(_, file)| file.language == Some(ShippedLanguage::Rust))
        {
            self.admit_calls(path, file.facts, work);
        }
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

    /// Records the nominal type behind each `&T` / `&mut T` implementation owner: method
    /// and field lookup through such a receiver also reaches `T`'s members.
    fn index_referents(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
    ) -> Option<()> {
        let mut owners = reference_owners::OwnersByPath::new();
        for (&path, file) in files
            .iter()
            .filter(|(_, file)| file.language == Some(ShippedLanguage::Rust))
        {
            let headers = file.headers()?;
            if headers.has_deref {
                // The headers count this work.
                let traits = deref::trait_headers(file, &mut Work::new())?;
                for implementation in file.facts.inherent_impls() {
                    self.index_local_deref(file, implementation, &traits, work);
                }
            }
            for reference in &headers.reference_owners {
                let owner = Target {
                    file: file.document,
                    symbol: &file.document.facts.symbols()[reference.ordinal],
                };
                if let Some(referent) =
                    self.type_target(file, reference.referent, work)
                        .filter(|referent| {
                            RustSymbolKind::Struct.matches(referent.symbol.kind)
                                || RustSymbolKind::Enum.matches(referent.symbol.kind)
                                || RustSymbolKind::Union.matches(referent.symbol.kind)
                        })
                {
                    self.referents
                        .insert(declaration_key(path, owner.symbol), (owner, referent));
                    if let Some(place) = self.key_path(owner) {
                        let referent =
                            declaration_key(referent.file.path.as_str(), referent.symbol);
                        let held = owners.entry(referent).or_default();
                        held.entry(place).or_insert(owner);
                    }
                }
            }
        }
        self.set_reference_owners(owners);
        Some(())
    }

    /// The nominal type a reference implementation owner refers to.
    fn referent(&self, owner: Target<'source>) -> Option<Target<'source>> {
        self.referents
            .get(&declaration_key(owner.file.path.as_str(), owner.symbol))
            .map(|(_, referent)| *referent)
    }

    /// The owner whose fields a receiver of `owner` reads: a reference owner's referent.
    fn field_owner(&self, owner: Target<'source>) -> Target<'source> {
        self.referent(owner).unwrap_or(owner)
    }

    /// Takes in the bounds of every Rust file, and the work of reading the headers.
    fn index_bounds(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        work: &mut Work,
    ) -> Option<()> {
        for (&path, file) in files
            .iter()
            .filter(|(_, file)| file.language == Some(ShippedLanguage::Rust))
        {
            let headers = file.headers()?;
            work.used = work.used.saturating_add(headers.used);
            for &(parameter, bound) in &headers.bounds {
                self.bounds
                    .entry((path, parameter))
                    .or_default()
                    .push(bound);
            }
        }
        Some(())
    }

    /// Fails unless the imports, the types of every file and the members at every path equal
    /// those of a build that takes nothing over, to the declaration.
    #[cfg(test)]
    fn check_prepared(
        &self,
        shared: &'source [StaticSource<'source>],
        input: &crate::ModulePlacementInput<'_>,
        admitted_binding: &(impl Fn(Target<'source>) -> bool + Sync),
    ) {
        // The comparison must not open the retained files' lookup tables.
        let configurations = RustConfigurations::new(input);
        let files = self
            .source_files
            .0
            .iter()
            .map(|(&path, file)| {
                let configuration =
                    configurations.for_file(path, file.document.placement.rust_package());
                let fresh = File::new(
                    file.document,
                    file.facts,
                    Some(&configuration),
                    admitted_binding,
                    &mut Work::new(),
                )
                .expect("the same source was admitted");
                if file.language == Some(ShippedLanguage::Rust) {
                    file.check_headers(&fresh);
                }
                (path, fresh)
            })
            .collect::<BTreeMap<_, _>>();
        let files = &Arc::new(files);
        let none = PreparedRust {
            is_in_pass: true,
            ..PreparedRust::default()
        };
        let work = &mut Work::new();
        let fresh = Self::new(files, shared, input, admitted_binding, work, none)
            .expect("the tables are built within the same bounds");
        let fresh = &fresh;
        assert_eq!(
            self.imports.every_import(),
            fresh.imports.every_import(),
            "the imports"
        );

        let declared = |target: Target<'source>| {
            let file = std::ptr::from_ref(target.file).addr();
            (file, std::ptr::from_ref(target.symbol).addr())
        };
        self.landings.check(&fresh.landings);
        let paths = |held: &Self| held.member_rows().every_path();
        assert_eq!(paths(self), paths(fresh), "the paths of the members");
        for path in paths(fresh) {
            let path = path.to_path();
            let member =
                |held: &Self| (held.has_member(&path), held.member_at(&path).map(declared));
            assert_eq!(member(self), member(fresh), "the member at {path:?}");
            let methods = |held: &Self| {
                let methods = held.methods_at(&path).into_iter().map(|method| {
                    let implementation = std::ptr::from_ref(method.implementation).addr();
                    (declared(method.target), implementation)
                });
                methods.collect::<Vec<_>>()
            };
            assert_eq!(methods(self), methods(fresh), "the methods at {path:?}");
        }
        for path in files.keys() {
            // Every list of the file in the same order, each type by its declaration.
            let types = |held: &Self| {
                let rows = held.types.rows(path)?;
                let types = rows.lists().map(|(ordinal, owner)| {
                    let bound = held.bind_owner(owner);
                    assert!(bound.is_ok(), "{owner:?} in {path} is gone");
                    let bound = bound.ok().flatten();
                    let ended = |ended: ReadCrate<'source>| (ended.path, ended.context);
                    let bound = bound.map(|row| (declared(row.owner), row.ended.map(ended)));
                    (*ordinal, bound)
                });
                Some(types.collect::<Vec<_>>())
            };
            assert_eq!(types(self), types(fresh), "the types {path} names");
        }
    }

    /// The nominal type the field `field` declares in the crate `file` is read in.
    fn declared_field_type(
        &self,
        file: &File<'source>,
        field: Target<'source>,
        work: &mut Work,
    ) -> Option<FieldType<'source>> {
        let named = self.named_field_type(file, field, work)?;
        let (owner, ended) = self.named_target(file, named)?;
        Some(FieldType {
            owner,
            ended: (ended != ReadCrate::reader(file)).then_some(ended),
        })
    }

    /// What the type names that the field `field` declares in the crate `file` is read in.
    fn named_field_type(
        &self,
        file: &File<'source>,
        field: Target<'source>,
        work: &mut Work,
    ) -> Option<NamedType<'source>> {
        let [annotation] = file.facts.rust_pattern_bindings(field.symbol.name_range?) else {
            return None;
        };
        let rift_syntax::StaticRustPatternSource::Type(head) = annotation.source else {
            return None;
        };
        self.named_edge_type(file, head, work)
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
            Some(context) => self.context_field(field, context),
            None => self.own_field(path),
        }?;
        Some((read.owner, read.ended.unwrap_or(declared)))
    }

    /// Takes in the other placements of each file several crates compile.
    fn place_shared(
        &mut self,
        files: &BTreeMap<&'source str, File<'source>>,
        shared: &'source [StaticSource<'source>],
        previous: Option<&ModuleSelection>,
    ) {
        for document in shared {
            let Some((&path, _)) = files.get_key_value(document.path.as_str()) else {
                continue;
            };
            self.placed.entry(path).or_default().push(document);
            if let Some(module) = document.placement.module() {
                let base = document.placement.module_path();
                let key = self.module_selection.projected_key(document.path, base);
                if let (Some(held), Some(changed)) = (previous, &mut self.reselected)
                    && held.projected_key(document.path, base) != key
                {
                    changed.projected.insert(document.path.clone());
                }
                let placed = |path: &[String]| {
                    let mut placed = path.to_vec();
                    stated_rows::apply_key(&mut placed, key.as_ref());
                    placed
                };
                let symbols = document.facts.symbols().iter();
                let modules = symbols.filter(|symbol| RustSymbolKind::Module.matches(symbol.kind));
                let inline = modules.filter_map(|symbol| {
                    let body = symbol.body_range?;
                    let file = document;
                    let path = Target { file, symbol }.admitted_path()?;
                    Some(InlineModule::new(placed(&path), body))
                });
                let paths = FileModulePaths::new(placed(base), inline.collect());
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
        file.rust_call_owners.join(&mut work.rust_owners);
        self.call_in_crate(file, call, work)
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
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        if file.skip_site(call.range) || replaced_item_use(file, call.callee_range) {
            return None;
        }
        self.module(file, call.range.start, work)?;
        let own = match call.callee {
            StaticCallee::Direct => self.direct_call(file, call, work),
            StaticCallee::Qualified => self.qualified_call(file, call, work),
            StaticCallee::Member { receiver, member } => {
                self.receiver_method_in_crate(file, receiver, file.text(member)?, work)
            }
            StaticCallee::Unsupported
            | StaticCallee::Constructor
            | StaticCallee::JvmObject { .. } => return None,
        };
        // The call may only have no target yet, since an argument waits for its owner.
        if own.is_some() || work.rust_owners.waits() {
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
            .or_else(|| {
                self.lookup_in_crate(file, range.start, &path, Namespace::ConstantOrStatic, work)
            })
            .or_else(|| self.lookup_in_crate(file, range.start, &path, Namespace::Type, work))
    }

    /// A use that imports a constant or static also imports the type of the same name.
    pub(super) fn type_beside_import(
        &self,
        file: &File<'source>,
        range: ByteRange,
        target: Target<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let kind = target.symbol.kind;
        if !RustSymbolKind::Constant.matches(kind) && !RustSymbolKind::Static.matches(kind) {
            return None;
        }
        let path = self.import_path(file, range, work)?;
        self.lookup(file, range.start, &path, Namespace::Type, work)
    }

    fn import_path(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Vec<String>> {
        if file.skip_site(range) || file.blocked(range.start) {
            return None;
        }
        let parts = file.use_parts(range, work)?;
        let parts = parts.iter().map(String::as_str).collect::<Vec<_>>();
        self.absolute_path(file, range.start, &parts, work)
    }

    /// Only a module in the selected build can publish a binding. A guarded
    /// caller can still read its own imports in the physical file.
    fn import_module(
        &self,
        file: &File<'source>,
        imported: &rift_syntax::StaticRustUse,
        work: &mut Work,
    ) -> Option<&[String]> {
        let (path, body) = self.selected_module_with_scope(file, imported.range.start, work)?;
        let scope = body.map_or(
            rift_syntax::ScopeRange::File,
            rift_syntax::ScopeRange::Inner,
        );
        (imported.scope == scope).then_some(path)
    }

    pub(super) fn import_source(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let path = self.import_module(file, file.rust_imports().at(range)?, work)?;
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
        if file.skip_site(range) || file.blocked(range.start) {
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
            let export = self.imports.at(&current)?.one()?;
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
        if file.skip_site(range) {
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
        if file.skip_site(range) {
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
                if !test_build::same_module(
                    self.module(file, binding.name.start, work)?,
                    self.module(file, position, work)?,
                ) {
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
            Binding::Found(binding)
                if test_build::same_module(
                    self.module(file, binding.name.start, work)?,
                    module,
                ) =>
            {
                Some(binding)
            }
            Binding::Found(_) | Binding::Missing => None,
            Binding::Blocked => {
                // A type and a value can be imported under the same module name.
                // A local binding still blocks the module lookup.
                let scope = inline_scope
                    .or_else(|| crate::analyzer::module::rust_file_scope(file.document.source))?;
                let mut path = module.to_vec();
                path.push(name.to_owned());
                if self.imports.at(&path)?.as_slice().len() < 2
                    || !matches!(
                        file.binding_where(
                            name,
                            position,
                            |binding| {
                                is_value_binding(binding.kind)
                                    && !(binding.scope == scope
                                        && matches!(
                                            binding.kind,
                                            StaticBindingKind::RustUse { .. }
                                        ))
                            },
                            work
                        ),
                        Binding::Missing
                    )
                {
                    return None;
                }
                return self
                    .lookup_in_crate(file, position, &path, Namespace::Value, work)
                    .filter(|(target, _)| callable_value(target));
            }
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
                    .filter(|target| file.admits(target.symbol.item_range, position))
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
                StaticBindingKind::RustValue { .. } => self.copied_callable(file, binding, work),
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
        if file.in_impl_or_trait(target.symbol) {
            return None;
        }
        Some(target)
    }

    fn qualified_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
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
                .bound_member(file, (position, None), binding, member, work)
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
            let is_alias = RustSymbolKind::TypeAlias.matches(owner.symbol.kind);
            // The arguments written after an alias are not those of the type behind it.
            let site = if is_alias {
                ArgumentSite::Unknown
            } else {
                owner_site(file, call.callee_range, &parts)
            };
            let (owner, declared) = self.behind_alias((owner, declared), |_| None, work)?;
            return self
                .inherent_method(file, position, (owner, member), site, work)
                .map(|method| (method, declared));
        }
        self.trait_path_call(file, call, &parts, work).map(read)
    }

    /// `Trait::method(value, ..)` where `Trait` is not a package-local declaration: the
    /// first argument's known owner selects the one implementation of a trait spelled
    /// `Trait` that declares `method` with a `self` receiver. Any other candidate count,
    /// or an unknown argument, leaves the call unresolved.
    fn trait_path_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        parts: &[&str],
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let [.., written_trait, member] = parts else {
            return None;
        };
        let argument = references::call_arguments(file.facts.receiver_arguments(), call.range)?;
        let argument = reference_operand(file, *argument);
        let references::ReceiverOwner::Target(owner, _) =
            self.receiver_owner(file, argument, work)?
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
            for method in self.methods_at(&path) {
                // The body of a trait outside the package is not declared here.
                if method.is_default() {
                    continue;
                }
                work.charge();
                let declared = self.method_file(method)?;
                let implemented = self
                    .implemented_traits(&method)?
                    .filter_map(|edge| declared.text(edge.target))
                    .any(|name| trait_name(name) == Some(*written_trait));
                let receiver = matches!(
                    self_kind(method.target),
                    Some(SelfKind::Value | SelfKind::Shared | SelfKind::Unique)
                );
                if !implemented || !receiver {
                    continue;
                }
                if self.reached(file, call.range.start, method, work).is_none()
                    || selected.replace(method.target).is_some()
                {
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
        // The methods of the implementations of the written trait for the type, each with how
        // the arguments of its header fit.
        let mut fits = Vec::new();
        if let Some(owner) = owner {
            let mut path = self.reader_path(file, position, owner)?;
            path.push(cast.member.to_owned());
            for method in self.methods_at(&path) {
                if method.is_default() {
                    continue;
                }
                work.charge();
                let declared = self.source_files.naming(method.target)?;
                let mut implemented = None::<receivers::Fit>;
                for edge in declared.heritage_from(method.implementation.type_path) {
                    if !self.implements_written_trait(
                        (file, cast.written_trait),
                        (declared, edge.target),
                        written_trait,
                        work,
                    )? {
                        continue;
                    }
                    let fit = self.trait_arguments_fit(
                        (file, cast.written_trait),
                        (declared, edge.target),
                        work,
                    )?;
                    implemented = Some(implemented.map_or(fit, |held| held.or(fit)));
                }
                // Implementations for `Holder<u8>` and `Holder<u16>` can write one trait, so
                // the paths of its arguments choose only among those for the self type.
                fits.extend(implemented.map(|fit| {
                    let is_for_self = self.has_self_arguments(
                        (file, cast.self_type),
                        (declared, method.implementation.type_path),
                        work,
                    );
                    (fit.by_path_where(is_for_self), method)
                }));
            }
        }
        // An implementation of the trait that admits none of the written arguments refuses the
        // call rather than leaving it to the trait's own member.
        if !fits.is_empty() {
            return receivers::fitting_method(&fits)
                .map(|method| method.target)
                .filter(|target| self.available(*target));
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
            let mut path = self.reader_path(file, position, owner)?;
            path.push(member.to_owned());
            return self
                .member_at(&path)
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
        let mut path = self.reader_path(file, position, owner)?;
        path.push(member.to_owned());
        let at = (file, position, site);
        self.visible_method(at, self.candidate_methods(at, &path)?, work)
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
        let Some(declared) = self.module_of(target, work) else {
            return false;
        };
        namespace_visible(source, declared, target.symbol.visibility.as_deref())
    }

    /// The one export whose target occupies the requested namespace.
    fn export_in_namespace_path<'row>(
        &self,
        exports: &'row imports::Exports,
        namespace: Namespace,
    ) -> Option<&'row imports::Export> {
        if let Some(export) = exports.one() {
            return Some(export);
        }
        let mut selected = None;
        for export in exports.as_slice() {
            if self.claimed(namespace, &export.target) {
                if selected.is_some() {
                    return None;
                }
                selected = Some(export.as_ref());
            }
        }
        selected
    }

    fn export_in_namespace<'row>(
        &self,
        exports: &'row imports::Exports,
        namespace: Namespace,
        work: &mut Work,
    ) -> Option<&'row imports::Export> {
        if let Some(export) = self.export_in_namespace_path(exports, namespace) {
            return Some(export);
        }
        let mut selected = None;
        for export in exports.as_slice() {
            let mut path = export.target.as_slice();
            let mut seen = BTreeSet::new();
            loop {
                work.charge();
                if self.claimed(namespace, path) {
                    if selected.is_some() {
                        return None;
                    }
                    selected = Some(export.as_ref());
                    break;
                }
                if !seen.insert(path.to_vec()) {
                    break;
                }
                let Some(next) = self.imports.at(path).and_then(|exports| exports.one()) else {
                    break;
                };
                path = &next.target;
            }
        }
        selected
    }

    /// Field privacy in the crate that declares the receiver's type.
    fn declaration_visible_in_crate(
        &self,
        file: &File<'source>,
        position: u64,
        target: Target<'source>,
        declared: ReadCrate<'source>,
        work: &mut Work,
    ) -> bool {
        let Some(source) = self.module(file, position, work) else {
            return false;
        };
        let namespace = match self.callable_context(declared, target) {
            Some(context) => self
                .context_modules(target.file.path.as_str())
                .get(context)
                .and_then(|scope| {
                    self.module_in(scope, target.symbol.item_range.start, false, work)
                })
                .map(|(path, _)| path),
            None => self.module_of(target, work),
        };
        namespace.is_some_and(|namespace| {
            namespace_visible(source, namespace, target.symbol.visibility.as_deref())
        })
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
    fn declared(&self, namespace: Namespace, path: &[String]) -> Stated<'source> {
        match namespace {
            Namespace::Type => self.item(TableName::Types, path),
            Namespace::Value => self.item(TableName::Values, path),
            Namespace::ConstantOrStatic => self.stated(TableName::ConstantsAndStatics, path),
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
        let table = match namespace {
            Namespace::Type => TableName::Types,
            Namespace::Value => TableName::Values,
            Namespace::ConstantOrStatic => TableName::ConstantsAndStatics,
        };
        match self.guarded(file, position, path, table) {
            Stated::Missing => {}
            Stated::Ambiguous => return None,
            Stated::Declared(target) => {
                return self
                    .accessible(file, position, path, target, work)
                    .then_some((target, ReadCrate::reader(file)));
            }
        }
        let written = path;
        // A `use` binding of a module names its target there. Without a declaration or an
        // alias at the path, a visible binding (a private import of an ancestor module, too)
        // is followed to its target; a cycle of bindings resolves nothing.
        let mut path = std::borrow::Cow::Borrowed(path);
        let mut followed = BTreeSet::new();
        let mut bound = BTreeMap::new();
        let mut binding_module = None;
        // How many names of the path a binding of a module above the item gives.
        let mut given = None;
        let target = loop {
            let Some(exports) = self.imports.at(path.as_ref()) else {
                match self.declared(namespace, &path) {
                    Stated::Declared(target) => break target,
                    Stated::Ambiguous => return None,
                    Stated::Missing => {}
                }
                let source = match binding_module {
                    Some(module) => module,
                    None => self.module(file, position, work)?,
                };
                let Some((target, names)) = self.through_module_binding(source, &path, work) else {
                    if binding_module.is_some()
                        || !followed.is_empty()
                        || !matches!(namespace, Namespace::Type)
                    {
                        return None;
                    }
                    return self.linked_type(file, position, source, &path, work);
                };
                // A module may re-export itself. A second expansion can only
                // make progress if it consumes more of the caller's path.
                let remaining = target.len() - names;
                if bound
                    .insert(target[..names].to_vec(), remaining)
                    .is_some_and(|last| remaining >= last)
                {
                    return None;
                }
                if !followed.insert(path.to_vec()) {
                    return None;
                }
                given = Some(names);
                path = std::borrow::Cow::Owned(target);
                continue;
            };
            let export = self.export_in_namespace(exports, namespace, work)?;
            if !namespace_visible(
                self.module(file, position, work)?,
                &export.module,
                export.visibility.as_deref(),
            ) {
                return None;
            }
            // Placed aliases point at the final declaration. Only a declaration
            // written here can end the walk before all exports have been checked.
            if self.states(table, &path) {
                break self.declared(namespace, &path).target()?;
            }
            if !followed.insert(path.to_vec()) {
                return None;
            }
            // An exact export replaces the whole path, including the suffix.
            bound.clear();
            binding_module = Some(export.module.as_slice());
            given = None;
            path = std::borrow::Cow::Owned(export.target.clone());
        };
        if !self.available(target) {
            return None;
        }
        // Through a binding, the item needs to be visible where the last binding names it;
        // the modules on its own path need not be visible from the source, but each must be
        // admitted.
        if binding_module.is_none() && given.is_none() {
            return self
                .accessible(file, position, &path, target, work)
                .then_some((target, ReadCrate::reader(file)));
        }
        let module = match binding_module {
            Some(module) => module,
            None => self.module(file, position, work)?,
        };
        let declared = declaration_namespace(&path, target)?;
        let ended = match path.first() {
            Some(key) if written.first() != Some(key) => self.keyed_crate(target, key),
            _ => ReadCrate::reader(file),
        };
        // The modules a path names below a bound module need to be visible as well.
        let named = given.unwrap_or(declared.len());
        ((1..=declared.len()).all(|length| !self.module_unavailable(&declared[..length]))
            && self.modules_visible(module, declared, named)
            && namespace_visible(module, declared, target.symbol.visibility.as_deref()))
        .then_some((target, ended))
    }

    /// `path` with the binding of its outermost bound module followed, read from the module
    /// `source`, and how many names of the answer that binding gives. The modules around
    /// `source` are declared, so none of them is a binding.
    fn through_module_binding(
        &self,
        source: &[String],
        path: &[String],
        work: &mut Work,
    ) -> Option<(Vec<String>, usize)> {
        let around = source
            .iter()
            .zip(path)
            .take_while(|(module, name)| module == name)
            .count();
        for length in around.max(1).saturating_add(1)..path.len() {
            work.charge();
            let (module, below) = path.split_at(length);
            let Some(exports) = self.imports.at(module) else {
                continue;
            };
            if self.states(TableName::Types, module) {
                continue;
            }
            let export = self.export_in_namespace_path(exports, Namespace::Type)?;
            if !self.module_path_visible(source, &export.module)
                || !namespace_visible(source, &export.module, export.visibility.as_deref())
            {
                return None;
            }
            let mut target = export.target.clone();
            let given = target.len();
            target.extend_from_slice(below);
            return Some((target, given));
        }
        None
    }

    /// The traits written on the header of the implementation `method` belongs to; none for
    /// an inherent one. The header is recorded with the method ([`Self::methods_at`]).
    fn implemented_traits(
        &self,
        method: &Method<'source>,
    ) -> Option<impl Iterator<Item = &'source rift_syntax::HeritageEdge>> {
        let files = &self.source_files.0;
        let declaring = files.get(method.implementation_file)?;
        Some(declaring.heritage_from(method.implementation.type_path))
    }

    fn available(&self, target: Target<'source>) -> bool {
        if is_rust_module(target) {
            record_module(target.file.path.as_str(), target.symbol);
        } else {
            record_declaration(target);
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
        if file.guard(position).is_some() {
            if !self.guarded_path_visible(file, position, source, target_namespace) {
                return false;
            }
        } else if !self.module_path_visible(source, target_namespace) {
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
            || (source.first().is_some_and(|key| test_build::is_test(key))
                && namespace_visible(source, target_namespace, visibility))
            || (target.symbol.kinds.contains(&SymbolKind::Callable)
                && self.has_method(path)
                && target_namespace
                    .split_last()
                    .is_some_and(|(_, module)| source == module))
    }

    /// Enclosing modules are present wherever the site exists. For a path
    /// into a sibling, prove the condition of each intervening module too.
    fn guarded_path_visible(
        &self,
        file: &File<'source>,
        position: u64,
        source: &[String],
        target: &[String],
    ) -> bool {
        for length in 1..=target.len() {
            let prefix = &target[..length];
            if source.starts_with(prefix) {
                continue;
            }
            let module = match self.guarded(file, position, prefix, TableName::Modules) {
                Stated::Missing if self.module_unavailable(prefix) => return false,
                Stated::Missing => self.stated(TableName::Modules, prefix),
                found => found,
            };
            match module {
                Stated::Missing => {}
                Stated::Ambiguous => return false,
                Stated::Declared(module) => {
                    if !namespace_visible(
                        source,
                        &prefix[..length - 1],
                        module.symbol.visibility.as_deref(),
                    ) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn module_path_visible(&self, source: &[String], target_namespace: &[String]) -> bool {
        (1..=target_namespace.len())
            .all(|length| !self.module_unavailable(&target_namespace[..length]))
            && self.modules_visible(source, target_namespace, 0)
    }

    /// Whether `source` sees each module on `target_namespace` past its first `given` names.
    fn modules_visible(
        &self,
        source: &[String],
        target_namespace: &[String],
        given: usize,
    ) -> bool {
        for length in given.saturating_add(1)..=target_namespace.len() {
            let module = &target_namespace[..length];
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
    ) -> Option<ResolvedPath<'source>> {
        let read = |path| Some((path, None));
        let (head, tail) = parts.split_first()?;
        if RustKeyword::SelfType.matches(head) {
            if let Some(owner) = self.structural_self(file, position) {
                let mut path = self.reader_path(file, position, owner)?;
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
                let mut path = self.reader_path(file, position, owner)?;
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
        if let Binding::Found(imported) = binding
            && let Some(target) = self.item(TableName::Types, &local).target()
            && self.reader_path(file, position, target).as_deref() == Some(local.as_slice())
        {
            let namespace = self.file_module_paths(file)?;
            let scope = namespace
                .inline
                .iter()
                .find(|inline| test_build::same_module(&inline.path, module))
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
                    let mut prefix = self.absolute_path(file, position, &imported, work)?;
                    prefix.extend(tail.iter().map(|part| (*part).to_owned()));
                    read(prefix)
                }
                _ => None,
            },
            Binding::Missing => {
                let mut path = local;
                path.extend(tail.iter().map(|part| (*part).to_owned()));
                if !self.has_item(TableName::Types, &path)
                    && !self.has_item(TableName::Values, &path)
                    && let Some((target, ended)) = self
                        .glob_target(file, position, head, Namespace::Type, None, work)
                        .and_then(GlobTarget::in_crate)
                {
                    let mut path = self.reader_path(file, position, target)?;
                    path.extend(tail.iter().map(|part| (*part).to_owned()));
                    return Some((path, Some((target, ended))));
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
        let imports = self.imports.globs(file.document.path.as_str())?;
        let module = self.module(file, position, work)?;
        let mut selected: Option<(rift_syntax::ScopeRange, GlobTarget<'source>)> = None;
        for &place in imports {
            work.charge();
            let Some(imported) = file.facts.rust_uses().get(place) else {
                continue;
            };
            let scope = imported.scope;
            if !file.visible_from(imported.range, position)
                || !scope.contains(position)
                || outer.is_some_and(|outer| scope == outer || !outer.encloses_scope(scope))
                || selected.is_some_and(|(previous, _)| {
                    previous != scope && scope.encloses_scope(previous)
                })
                || !test_build::same_module(self.module(file, imported.range.start, work)?, module)
            {
                continue;
            }
            let parts = file.use_parts(imported.range, work)?;
            let parts = parts.iter().map(String::as_str).collect::<Vec<_>>();
            let Some(path) = self.absolute_path(file, position, &parts, work) else {
                continue;
            };
            // A child importing its parent also sees the parent's module-level
            // globs. A declaration there shadows them. Only walk up the chain
            // of ancestors, never sideways into a sibling's private imports.
            let mut open = vec![path];
            let mut visited = BTreeSet::new();
            while let Some(mut path) = open.pop() {
                work.charge();
                path.push(name.to_owned());
                if let Some((target, ended)) =
                    self.lookup_in_crate(file, position, &path, namespace, work)
                {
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
                    continue;
                }
                let parent = &path[..path.len() - 1];
                if parent.len() >= module.len()
                    || !test_build::same_module(&module[..parent.len()], parent)
                    || self.claimed(namespace, &path)
                    || self.imports.at(&path).is_some()
                    || !visited.insert(parent.len())
                {
                    continue;
                }
                for &at in imports {
                    work.charge();
                    let glob = &file.facts.rust_uses()[at];
                    let start = glob.range.start;
                    if file.visible_from(glob.range, position)
                        && self
                            .module(file, start, work)
                            .is_some_and(|path| test_build::same_module(path, parent))
                        && glob.scope.resolve(file.document.source)
                            == self.module_scope(file, start, work)
                        && let Some(mut imported) = self.import_path(file, glob.range, work)
                    {
                        // Keep the parent's relative path in the reader's build.
                        imported[0].clone_from(&module[0]);
                        open.push(imported);
                    }
                }
            }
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
        #[cfg(test)]
        call_admission_tests::KEY_PATHS.set(call_admission_tests::KEY_PATHS.get() + 1);
        let source = target.file.path.as_str();
        let mut path = target.admitted_path()?;
        let key = match self.shared_module(target) {
            Some(module) => self.shared_files.get(&(source, module))?.base.first(),
            None => self.crate_keys.get(source).and_then(|keys| keys.first()),
        };
        stated_rows::apply_key(&mut path, key);
        if self.test_only(target) {
            test_build::in_test(&mut path);
        }
        Some(path)
    }

    fn module(&self, file: &File<'source>, position: u64, work: &mut Work) -> Option<&[String]> {
        self.module_with_scope(file, position, work)
            .map(|(path, _)| path)
    }

    fn module_at(&self, file: &str, position: u64, work: &mut Work) -> Option<&[String]> {
        record_declarations(file);
        let scope = self.own_modules(file)?;
        self.module_in(scope, position, false, work)
            .map(|(path, _)| path)
    }

    /// The module that declares `target`, at the other placement of its file it is declared
    /// at or in the own crate of the file.
    fn module_of(&self, target: Target<'source>, work: &mut Work) -> Option<&[String]> {
        record_declaration(target);
        let path = target.file.path.as_str();
        let shared = self.shared_module(target);
        let scope = shared.and_then(|module| self.shared_files.get(&(path, module)));
        let position = target.symbol.item_range.start;
        if scope.is_none() && self.source_files.0.get(path)?.guard(position).is_some() {
            return Some(Self::physical_module(self.physical_modules(path)?, position, work).0);
        }
        let scope = scope.or_else(|| self.own_modules(path))?;
        self.module_in(scope, position, false, work)
            .map(|(path, _)| path)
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
        if file.guard(position).is_some() {
            let path = file.document.path.as_str();
            let paths = self
                .file_module_paths(file)
                .or_else(|| self.physical_modules(path))?;
            return Some(Self::physical_module(paths, position, work));
        }
        self.selected_module_with_scope(file, position, work)
    }

    fn selected_module_with_scope(
        &self,
        file: &File<'source>,
        position: u64,
        work: &mut Work,
    ) -> Option<(&[String], Option<ByteRange>)> {
        self.module_in(
            self.file_module_paths(file)?,
            position,
            file.admission_at(position).test_only(),
            work,
        )
    }

    fn physical_module<'scope>(
        paths: &'scope FileModulePaths,
        position: u64,
        work: &mut Work,
    ) -> (&'scope [String], Option<ByteRange>) {
        paths
            .enclosing(position, work)
            .map_or((&paths.base, None), |module| {
                (module.path.as_slice(), Some(module.body))
            })
    }

    fn module_in<'scope>(
        &self,
        namespace: &'scope FileModulePaths,
        position: u64,
        test: bool,
        work: &mut Work,
    ) -> Option<(&'scope [String], Option<ByteRange>)> {
        let base = if test {
            namespace.test_base.as_slice()
        } else {
            namespace.base.as_slice()
        };
        let crate_name = base.first()?;
        if self
            .single_roots
            .get(crate_name)
            .is_some_and(|single| !single.0)
        {
            return None;
        }
        let (path, scope) = namespace
            .enclosing(position, work)
            .map_or((base, None), |module| {
                let path = if test {
                    &module.test_path
                } else {
                    &module.path
                };
                (path.as_slice(), Some(module.body))
            });
        super::replay::module_available(path, || {
            (1..=path.len()).all(|length| !self.module_unavailable(&path[..length]))
        })
        .then_some((path, scope))
    }

    fn module_unavailable(&self, path: &[String]) -> bool {
        #[cfg(test)]
        call_admission_tests::PREFIXES.set(call_admission_tests::PREFIXES.get() + 1);
        if path.len() > 1
            && let Some(plain) = test_build::normal(path)
            && self.states(TableName::Modules, &plain)
            && !self.states(TableName::Modules, path)
        {
            return true;
        }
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
        self.admission_at(range.start).admitted() != Some(true)
    }

    pub(super) fn inactive(&self, range: ByteRange) -> bool {
        self.admission_at(range.start).admitted() == Some(false)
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

/// What is written around a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Around {
    /// `&value` or `&mut value`.
    Reference(receivers::Reference),
    /// `(value)`.
    Parentheses,
    /// `value?`.
    Try,
}

/// The value inside the outermost reference, parentheses or `?` written at `range`; `None`
/// for a value with none of these around it.
fn inner_value(file: &File<'_>, range: ByteRange) -> Option<(Around, ByteRange)> {
    let text = file.text(range)?;
    let (around, inner) = if let Some(rest) = text.strip_prefix('&') {
        let rest = rest.trim_start();
        let unique = rest
            .strip_prefix(RustKeyword::Mut.as_str())
            .filter(|after| after.starts_with(char::is_whitespace));
        match unique {
            Some(value) => (Around::Reference(receivers::Reference::Unique), value),
            None => (Around::Reference(receivers::Reference::Shared), rest),
        }
    } else if is_parenthesized(text) {
        (Around::Parentheses, text.get(1..text.len() - 1)?)
    } else {
        (Around::Try, text.strip_suffix('?')?)
    };
    let inner = inner.trim();
    (!inner.is_empty()).then_some(())?;
    Some((around, receivers::subrange(file, range, inner)?))
}

/// Whether the parenthesis that opens `text` closes at its end, unlike in `(a).b(c)`.
fn is_parenthesized(text: &str) -> bool {
    if !text.starts_with('(') {
        return false;
    }
    let mut depth = 0_usize;
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 {
            return index + 1 == text.len();
        }
    }
    false
}

/// The operand of `&value`, `&mut value` or a parenthesized value, else the range itself.
fn reference_operand(file: &File<'_>, mut range: ByteRange) -> ByteRange {
    // Each step removes at least one byte of the bounded argument text.
    while let Some((Around::Reference(_) | Around::Parentheses, inner)) = inner_value(file, range) {
        range = inner;
    }
    range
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
    record_declaration(method);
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
    if let Some(typed) = after.strip_prefix(':') {
        let written = typed.split([',', ')']).next()?;
        let (references, inner) = receivers::split_references(written);
        if !RustKeyword::SelfType.matches(inner) {
            return Some(SelfKind::Other);
        }
        return Some(match references.as_slice() {
            [] => SelfKind::Value,
            [receivers::Reference::Shared] => SelfKind::Shared,
            [receivers::Reference::Unique] => SelfKind::Unique,
            _ => SelfKind::Other,
        });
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

/// The segments of a written path. Generic arguments (`Holder::<A>::new`, `Holder<A>`) and
/// a qualified self type without a trait (`<Holder<A>>::new`) name the same declarations
/// as the plain path; a path through `<T as Trait>` or any other shape gives none;
/// `trait_cast` reads a call written through `<T as Trait>`.
fn path_segments<'text>(source: &'text str, work: &mut Work) -> Option<Vec<&'text str>> {
    // Only the split is shared by spelling. The bindings and the module
    // of each occurrence still decide which declaration the path names.
    if !work.rust_owners.joined {
        return split_path(source, work);
    }
    if let Some(known) = work.rust_owners.segments.get(source) {
        return Some(
            known
                .as_ref()?
                .iter()
                .map(|range| &source[range.clone()])
                .collect(),
        );
    }
    let parts = split_path(source, work);
    let ranges = parts.as_ref().map(|parts| {
        parts
            .iter()
            .map(|part| {
                let range = source
                    .as_bytes()
                    .subslice_range(part.as_bytes())
                    .expect("segment in path");
                range.start..range.end
            })
            .collect()
    });
    work.rust_owners.segments.insert(source.into(), ranges);
    parts
}

fn split_path<'text>(source: &'text str, work: &mut Work) -> Option<Vec<&'text str>> {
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
        path.extend(split_path(inner, work)?);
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
    if let Some(plain) = test_build::normal(source) {
        let declared = test_build::normal(namespace);
        return namespace_visible(&plain, declared.as_deref().unwrap_or(namespace), visibility);
    }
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
    use super::{FileModulePaths, InlineModule, Namespaces, Work};
    use crate::static_resolution::replay::record_step;
    use rift_syntax::{
        ByteRange, StaticCall, StaticCallee, StaticFacts, StaticFactsParts, SyntaxLimits,
    };

    std::thread_local! {
        pub(super) static PREFIXES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static KEY_PATHS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static ADMISSIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static ALIAS_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        pub(super) static TYPE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn with_crate(
        source: &str,
        check: impl for<'a> Fn(&Namespaces<'a>, &super::File<'a>),
    ) {
        use crate::static_resolution::{resolve_by, tests::resolution_by};

        let manifest = ("Cargo.toml", "[package]\nname='app'\nversion='0.1.0'\n");
        resolution_by(
            "rust",
            &[("src/lib.rs", source)],
            &[manifest],
            &|graph, documents, input| {
                resolve_by(graph, (documents, &[]), input, |index, _, _| {
                    check(
                        index.rust(),
                        index.files.get("src/lib.rs").expect("crate root"),
                    );
                })
            },
        );
    }

    fn call_work(source: &str, count: usize) -> usize {
        let used = std::cell::Cell::new(0);
        with_crate(source, |namespaces, file| {
            assert_eq!(file.facts.calls().len(), count);
            for call in file.facts.calls() {
                let mut work = Work::new();
                namespaces.call(file, call, &mut work).expect("method");
                used.set(used.get() + work.used);
            }
        });
        used.get()
    }

    #[test]
    fn reference_answers_are_shared_by_successive_calls() {
        use std::fmt::Write as _;

        let visits = |count| {
            let mut source = "pub struct K;
                pub trait Read { fn read(self) -> &'static K; }
                impl Read for K { fn read(self) -> &'static K { &K } }
                impl Read for &K { fn read(self) -> &'static K { &K } }
                pub fn run(a0: &K) {"
                .to_owned();
            for at in 1..=count {
                write!(source, "let a{at} = a{}.read();", at - 1).expect("call");
            }
            source.push('}');
            call_work(&source, count)
        };
        let small = visits(32);
        let large = visits(64);
        assert!(
            small > 0 && large <= 3 * small,
            "reference work grew from {small} to {large}"
        );
    }

    #[test]
    fn wide_tuple_matching_reads_each_argument_once() {
        let visits = |width| {
            let yes = "u8,".repeat(width);
            let no = "u16,".repeat(width);
            let source = format!(
                "pub struct Pick<T>(T);
                impl Pick<({no})> {{ pub fn select(&self) {{}} }}
                impl Pick<({yes})> {{ pub fn select(&self) {{}} }}
                pub fn run(value: Pick<({yes})>) {{ value.select(); }}"
            );
            call_work(&source, 1)
        };
        let small = visits(32);
        let large = visits(64);
        assert!(
            small > 0 && large <= 3 * small,
            "tuple work grew from {small} to {large}"
        );
    }

    #[test]
    fn repeated_calls_reuse_the_written_types_and_file_conditions() {
        let source = "use std::sync::Arc as Shared; struct Item; impl Item { fn go(&self) {} }
                      #[cfg(test)] fn check() {}
                      fn run(a: Shared<Item>, b: Vec<Item>) { a.go(); b.go(); a.go(); b.go(); }";
        with_crate(source, |namespaces, file| {
            let calls = file.facts.calls();
            assert_eq!(calls.len(), 4);
            // Preparation can have read the first condition on another worker.
            assert!(!file.conditional(calls[0].range));
            ADMISSIONS.set(0);
            let mut work = Work::new();
            ALIAS_WALKS.set(0);
            TYPE_READS.set(0);
            for call in calls {
                let StaticCallee::Member { receiver, .. } = call.callee else {
                    panic!("member call");
                };
                let found = namespaces.pointer_method(file, receiver, "go", &mut work);
                let expected = (file.text(receiver) == Some("a")).then_some("go");
                assert_eq!(
                    found.map(|(method, _)| method.symbol.name.as_str()),
                    expected
                );
            }
            // Shared<Item>, its Item and Vec<Item>. Only the two wrappers
            // need a pointer check. The condition belongs to the whole file.
            assert_eq!(
                (ALIAS_WALKS.get(), TYPE_READS.get(), ADMISSIONS.get()),
                (3, 2, 0)
            );
        });
    }

    #[test]
    fn pointer_lookup_reads_the_wrapper_once() {
        let source = "use std::sync::Arc as Shared; struct Item; impl Item { fn go(&self) {} }
                      fn run(a: Shared<Item>, b: Vec<Item>) { a.go(); b.go(); }";
        with_crate(source, |namespaces, file| {
            let calls = file.facts.calls();
            assert_eq!(calls.len(), 2);
            for call in calls {
                let StaticCallee::Member { receiver, .. } = call.callee else {
                    panic!("member call");
                };
                TYPE_READS.set(0);
                let found = namespaces.pointer_method(file, receiver, "go", &mut Work::new());
                let expected = (file.text(receiver) == Some("a")).then_some("go");
                assert_eq!(
                    found.map(|(method, _)| method.symbol.name.as_str()),
                    expected
                );
                assert_eq!(TYPE_READS.get(), 1);
            }
        });
    }

    #[test]
    fn a_local_path_without_an_import_reads_no_competing_declaration() {
        let source = "struct Item; fn run() { Item::go(); }";
        with_crate(source, |namespaces, file| {
            let position = file.facts.calls()[0].range.start;
            KEY_PATHS.set(0);
            let (path, imported) = namespaces
                .resolved_path_in_crate(file, position, &["Item", "go"], &mut Work::new())
                .expect("local path");
            assert!(path.ends_with(&["Item".to_owned(), "go".to_owned()]));
            assert!(imported.is_none());
            assert_eq!(KEY_PATHS.get(), 0);
        });
    }

    #[test]
    fn calls_visit_only_the_boundaries_needed_to_find_their_module() {
        use crate::static_resolution::{resolve_by, tests::resolution_by};
        use std::cell::Cell;
        use std::fmt::Write as _;

        let visits = |count: usize| {
            let mut source = String::new();
            for index in 0..count {
                writeln!(source, "mod m{index} {{}}").expect("module");
            }
            source.push_str("fn leaf() {}\nfn run() {\n");
            source.push_str(&"leaf();\n".repeat(count));
            source.push_str("}\n");
            let manifest = ("Cargo.toml", "[package]\nname='app'\nversion='0.1.0'\n");
            let used = Cell::new(0);
            resolution_by(
                "rust",
                &[("src/lib.rs", &source)],
                &[manifest],
                &|graph, documents, input| {
                    resolve_by(graph, (documents, &[]), input, |index, _, _| {
                        let file = index.files.get("src/lib.rs").expect("crate root");
                        let namespaces = index.rust();
                        let paths = namespaces.file_module_paths(file).expect("module paths");
                        assert_eq!(paths.inline.len(), count);
                        assert_eq!(file.facts.calls().len(), count);
                        let mut work = Work::new();
                        for call in file.facts.calls() {
                            assert_eq!(
                                namespaces.module_in(paths, call.range.start, false, &mut work),
                                Some((paths.base.as_slice(), None))
                            );
                        }
                        used.set(work.used);
                    })
                },
            );
            used.get()
        };
        let small = visits(64);
        let large = visits(128);
        assert!(
            small > 0 && large <= 3 * small,
            "{small} range visits grew to {large}"
        );
    }

    #[test]
    fn calls_in_one_module_check_each_prefix_once_per_pass() {
        const CALLS: usize = 12_000;
        let body = "leaf();\n".repeat(CALLS);
        let source = format!("mod inner {{ fn run() {{ {body} }} }}\nfn run() {{ leaf(); }}");
        let document = crate::static_resolution::tests::syntax("src/outer.rs", &source);
        let calls = document
            .facts()
            .static_facts()
            .expect("static facts")
            .calls();
        assert_eq!(calls.len(), CALLS + 1);
        let end = u64::try_from(source.find("}\n").expect("module end")).expect("offset");
        let outer = vec!["app".to_owned(), "outer".to_owned()];
        let mut inner = outer.clone();
        inner.push("inner".to_owned());
        let scope = ByteRange { start: 0, end };
        let paths = FileModulePaths::new(outer, vec![InlineModule::new(inner, scope)]);
        let namespaces = Namespaces::default();
        let run = |test| {
            let inline = &paths.inline[0];
            let (inner, outer) = if test {
                (&inline.test_path, &paths.test_base)
            } else {
                (&inline.path, &paths.base)
            };
            PREFIXES.set(0);
            let mut work = Work::new();
            for (at, call) in calls.iter().enumerate() {
                let found = namespaces.module_in(&paths, call.range.start, test, &mut work);
                let expected = if at < CALLS {
                    (inner.as_slice(), Some(scope))
                } else {
                    (outer.as_slice(), None)
                };
                assert_eq!(found, Some(expected));
            }
            PREFIXES.get()
        };
        let depth = paths.inline[0].path.len();
        for test in [false, true] {
            assert_eq!(run(test), CALLS * depth + paths.base.len());
            for _ in 0..2 {
                let (checked, questions) =
                    record_step("src/outer.rs", &std::sync::Arc::default(), || run(test));
                assert!(questions.is_some());
                assert_eq!(checked, depth + paths.base.len());
            }
        }
    }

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
