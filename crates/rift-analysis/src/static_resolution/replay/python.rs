//! The tables the Python steps read, carried from one publication to the next.
//!
//! Every row is what one file states: the module it is, the names it writes to, the members
//! its classes declare, and one step of each chain that leads out of it: an import, a base,
//! an alias. A lookup walks the chain itself. So no row holds what other files decide
//! further on, and an edit changes the rows of the edited file and of the files whose own
//! step gets another answer.
//!
//! A chain is stated in a stage of its own ([`Chain`]). The steps of one stage read the
//! chains stated before it, and find their own and the later ones empty.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::ProjectPath;
use rift_syntax::{ByteRange, ShippedLanguage};

use super::super::external::PythonOwners;
use super::super::python_edges::file_rows;
use super::super::{Index, Work};
use super::askers::{Asker, Askers, Question, Stage, Step};
use super::changed_rows::ChangedRows;
use super::edited::{EditedFile, ReadAlike};
use super::lookups::{Asked, Cell, Interned, Row, TableName, record_presence, record_row};
use super::shared_map::SharedMap;
use super::{
    ShiftedFile, StaticReplay, Succession, record_file, record_name, record_placeless_step,
};

/// The chains that lead from one file to the next, in the order they are stated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Chain {
    /// From an imported name to the name of the module it is imported from.
    Imports,
    Calls,
    /// From a class to its bases.
    Bases,
    /// From a module alias to what it is assigned.
    Aliases,
}

impl Chain {
    const ALL: [Self; 4] = [Self::Imports, Self::Calls, Self::Bases, Self::Aliases];

    /// The stage of the steps that state this chain.
    const fn stage(self) -> Stage {
        Stage(match self {
            Self::Calls => 131,
            Self::Imports => 128,
            Self::Bases => 129,
            Self::Aliases => 130,
        })
    }

    const fn step(self) -> Step {
        Step::Table(self.stage())
    }
}

/// The module one file is.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::static_resolution) struct ModuleFile {
    pub(in crate::static_resolution) name: Box<str>,
    /// The directory the import path of the module starts in.
    pub(in crate::static_resolution) root: Box<str>,
    pub(in crate::static_resolution) package: bool,
    pub(in crate::static_resolution) stub: bool,
}

/// What a file states without reading another one.
#[derive(Debug, Default)]
pub(in crate::static_resolution) struct FileRows {
    pub(in crate::static_resolution) module: Option<ModuleFile>,
    /// The members the file writes to through a receiver that has to be looked up, with that
    /// receiver. Ordered by the member, and the writes to one member as the file has them.
    pub(in crate::static_resolution) writes: Vec<(Box<str>, ByteRange)>,
    /// Each class with a member its methods write through their own receiver, in order and
    /// each once.
    pub(in crate::static_resolution) instance_writes: Vec<(Arc<str>, Box<str>)>,
    /// Each class with a member it declares, in order and each once.
    pub(in crate::static_resolution) members: Vec<(Arc<str>, Box<str>)>,
}

/// Where the import of one name leads.
#[derive(Debug)]
pub(in crate::static_resolution) struct Link {
    pub(in crate::static_resolution) name: Box<str>,
    /// The file and the name there; `None` where the import ends the chain.
    pub(in crate::static_resolution) target: Option<(Box<str>, Box<str>)>,
}

/// A class as a base names it.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::static_resolution) enum Base {
    /// A class of the selected sources: its file and its qualified name.
    Declared(Box<str>, Box<str>),
    Object,
    Generic,
    /// A class outside the selected sources, by the start of the base expression.
    External(u64),
}

/// The bases one class names; `None` for a base nothing is known of.
#[derive(Debug)]
pub(in crate::static_resolution) struct ClassBases {
    pub(in crate::static_resolution) class: Box<str>,
    pub(in crate::static_resolution) bases: Vec<Option<Base>>,
}

/// The declaration a module alias is assigned.
#[derive(Debug)]
pub(in crate::static_resolution) struct AliasTarget {
    pub(in crate::static_resolution) path: Box<str>,
    pub(in crate::static_resolution) qualified_name: Box<str>,
    pub(in crate::static_resolution) ordinal: usize,
    /// Whether the declaration can be an alias itself, which a class cannot.
    pub(in crate::static_resolution) leads_on: bool,
}

/// A name the module binds once, to another name. A file has one row of a name at most, so
/// the name finds it wherever the assignment stands.
#[derive(Debug)]
pub(in crate::static_resolution) struct Alias {
    pub(in crate::static_resolution) name: Box<str>,
    pub(in crate::static_resolution) target: AliasTarget,
}

/// A caller is empty for module execution. An empty path denotes a possible
/// callback known only by spelling.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::static_resolution) enum Invocation {
    Writer(Box<str>),
    Function(Box<str>, Box<str>),
    Call(Box<str>, Box<str>, Box<str>),
}

impl ChainRow for Invocation {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Writer(a) => a.len(),
            Self::Function(a, b) => a.len() + b.len(),
            Self::Call(a, b, c) => a.len() + b.len() + c.len(),
        }
    }
}

type Function = (Arc<str>, Arc<str>);

/// Invert only the rows of an edited file. The empty path is a name-only
/// call, linked to each function of that name. An empty caller is a module.
#[derive(Clone, Debug, Default)]
struct Callers {
    incoming: SharedMap<Function, Arc<BTreeSet<Function>>>,
    writers: BTreeSet<Function>,
    bytes: usize,
}

impl Callers {
    fn update(&mut self, path: &Arc<str>, rows: &[Invocation], add: bool) {
        let local = |name: &str| (Arc::clone(path), Arc::<str>::from(name));
        let size = |key: &Function| {
            ENTRY_BYTES + std::mem::size_of::<Function>() + key.0.len() + key.1.len()
        };
        for row in rows {
            let (target, caller) = match row {
                Invocation::Writer(name) => {
                    let key = local(name);
                    if !add {
                        if self.writers.remove(&key) {
                            self.bytes -= size(&key);
                        }
                    } else if self.writers.insert(key.clone()) {
                        self.bytes += size(&key);
                    }
                    continue;
                }
                Invocation::Function(name, qualified) => {
                    (local(qualified), (Arc::from(""), Arc::from(&**name)))
                }
                Invocation::Call(caller, to, name) => {
                    ((Arc::from(&**to), Arc::from(&**name)), local(caller))
                }
            };
            if add && self.incoming.get(&target).is_none() {
                self.incoming.insert(target.clone(), Arc::default());
                self.bytes += size(&target);
            }
            if let Some(callers) = self.incoming.get_mut(&target) {
                let callers = Arc::make_mut(callers);
                if add {
                    if callers.insert(caller.clone()) {
                        self.bytes += size(&caller);
                    }
                } else if callers.remove(&caller) {
                    self.bytes -= size(&caller);
                    if callers.is_empty() {
                        self.incoming.remove(&target);
                        self.bytes -= size(&target);
                    }
                }
            }
        }
    }
}

/// What one step states.
enum Stated {
    Calls(Vec<Invocation>),
    Imports(Vec<Link>),
    Bases(Vec<ClassBases>),
    Aliases(Vec<Alias>),
}

impl Stated {
    const fn nothing(chain: Chain) -> Self {
        match chain {
            Chain::Calls => Self::Calls(Vec::new()),
            Chain::Imports => Self::Imports(Vec::new()),
            Chain::Bases => Self::Bases(Vec::new()),
            Chain::Aliases => Self::Aliases(Vec::new()),
        }
    }
}

impl Row for Link {
    fn cells(&self, cells: &mut Vec<Cell>) {
        let target = self.target.as_ref();
        target.map(|(path, name)| (&**path, &**name)).cells(cells);
    }
}

impl Row for Base {
    /// An external class is stated without its position: no answer depends on where it is
    /// written.
    fn cells(&self, cells: &mut Vec<Cell>) {
        match self {
            Self::Declared(path, name) => (&**path, &**name).cells(cells),
            Self::Object => cells.push(Cell::Count(0)),
            Self::Generic => cells.push(Cell::Count(1)),
            Self::External(_) => cells.push(Cell::Count(2)),
        }
    }
}

impl Row for ClassBases {
    fn cells(&self, cells: &mut Vec<Cell>) {
        self.bases.cells(cells);
    }
}

impl Row for Alias {
    fn cells(&self, cells: &mut Vec<Cell>) {
        let target = &self.target;
        (&*target.path, &*target.qualified_name).cells(cells);
        cells.push(Cell::Count(target.ordinal));
        cells.push(Cell::Count(usize::from(target.leads_on)));
    }
}

/// The files that write to a member. A lookup reads the writes in each file it gets to, and
/// records that file.
struct Writers<'rows>(&'rows [Arc<str>]);

impl Row for Writers<'_> {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.push(Cell::Count(self.0.len()));
        cells.extend(self.0.iter().map(|path| Cell::text(path)));
    }
}

/// One file of a module name.
#[derive(Clone, Debug)]
struct Placed {
    path: Arc<str>,
    root: Arc<str>,
    package: bool,
    stub: bool,
}

/// The files that hold one module name, by path, and the one the name selects.
#[derive(Clone, Debug, Default)]
struct Module {
    files: Vec<Placed>,
    /// `None` where several import roots hold the name: their order is unknown here.
    path: Option<Arc<str>>,
    /// The stub a type checker reads for `path`.
    checked: Option<Arc<str>>,
}

impl Module {
    /// Selects the file the runtime path finder imports and the one a type checker reads.
    /// Both take a regular package before a module file of the same name; the checker takes a
    /// stub first in each place, so it differs from the runtime file only where it reads a
    /// stub.
    fn select(&mut self) {
        let mut pairs = self.files.windows(2);
        let one_root = pairs.all(|pair| pair[0].root == pair[1].root);
        let find = |package: bool, stub: bool| {
            let mut files = self.files.iter().rev().filter(|_| one_root);
            files
                .find(|file| file.package == package && file.stub == stub)
                .map(|file| Arc::clone(&file.path))
        };
        let runtime = find(true, false).or_else(|| find(false, false));
        let checked = find(true, true)
            .or_else(|| find(true, false))
            .or_else(|| find(false, true))
            .or_else(|| find(false, false));
        self.checked = runtime
            .as_ref()
            .and_then(|runtime| checked.clone().filter(|checked| checked != runtime));
        self.path = runtime.or(checked);
    }
}

/// What one entry of a map takes beside its key and its row.
const ENTRY_BYTES: usize = 48;

/// The Python tables of one publication. Clones share every row that stays.
#[derive(Clone, Debug, Default)]
pub(in crate::static_resolution) struct PythonTables {
    /// The last chain that is stated. The lookups find the later ones empty.
    stated: Option<Chain>,
    /// Retry the unlisted steps even if the next build has no edits.
    pub(in crate::static_resolution) limited: bool,
    calls: SharedMap<Arc<str>, Arc<[Invocation]>>,
    calls_changed: bool,
    callers: Callers,
    files: SharedMap<Arc<str>, Arc<FileRows>>,
    imports: SharedMap<Arc<str>, Arc<[Link]>>,
    bases: SharedMap<Arc<str>, Arc<[ClassBases]>>,
    aliases: SharedMap<Arc<str>, Arc<[Alias]>>,
    modules: SharedMap<Arc<str>, Module>,
    /// The names a module lies below, with how many: `a` and `a.b` for the module `a.b.c`.
    packages: SharedMap<Arc<str>, usize>,
    /// The stub a type checker reads for a runtime file.
    stubs: SharedMap<Arc<str>, Arc<str>>,
    /// Every member name, with how many classes declare it.
    member_names: SharedMap<Arc<str>, usize>,
    /// Every name of a member that methods write through their own receiver, with how many
    /// classes do.
    instance_write_names: SharedMap<Arc<str>, usize>,
    /// The files that write to a member through another receiver, by the name of the member
    /// and in path order.
    writers: SharedMap<Arc<str>, Arc<Vec<Arc<str>>>>,
    deferred: BTreeSet<(String, String)>,
    owners: PythonOwners,
    /// The steps that read more than a list holds. They run whenever a Python row can change.
    unlisted: BTreeSet<(Chain, ProjectPath)>,
    bytes: usize,
}

/// What a publication hands to the replay beside its Python tables.
#[derive(Debug)]
pub(in crate::static_resolution) struct PythonSuccession {
    pub(super) tables: Arc<PythonTables>,
    /// The rows that differ from the previous publication. `None` when the tables were
    /// built without it, or when it answered for another owner.
    pub(super) changed: Option<ChangedRows>,
    /// How many steps stated a chain.
    pub(super) steps: usize,
}

/// Records a lookup of the row at `key`, whose address does not change while the steps of a
/// stage run. A caller that reads a file the row names records that file.
fn record_lookup<Q: Asked + ?Sized, V>(table: TableName, key: &Q, held: Option<&V>) {
    let address = held.map(|held| std::ptr::from_ref(held).addr());
    record_row(table.into(), key, address, |_| {});
}

/// Records that the step asked only whether there is a row at `key`.
fn record_held<Q: Asked + ?Sized, V>(table: TableName, key: &Q, held: Option<&V>) {
    let address = held.map(|held| std::ptr::from_ref(held).addr());
    record_presence(table.into(), key, address);
}

impl PythonTables {
    fn states(&self, chain: Chain) -> bool {
        self.stated >= Some(chain)
    }

    /// The bytes the tables take, with what they share with an earlier publication.
    pub(super) const fn bytes(&self) -> usize {
        self.bytes
    }

    #[cfg(test)]
    pub(super) fn member_writes(&self, path: &str) -> Option<(usize, usize)> {
        let rows = self.files.get(path)?;
        Some((rows.writes.len(), rows.instance_writes.len()))
    }

    /// The file a module name selects.
    pub(in crate::static_resolution) fn module_path(&self, name: &str) -> Option<&str> {
        let module = self.modules.get(name);
        record_lookup(TableName::PythonModules, name, module);
        module?.path.as_deref()
    }

    /// Whether the selected sources hold a module named `name`, selected or not.
    pub(in crate::static_resolution) fn names_module(&self, name: &str) -> bool {
        let module = self.modules.get(name);
        record_held(TableName::PythonModules, name, module);
        module.is_some()
    }

    /// Whether a module lies below `name`.
    pub(in crate::static_resolution) fn names_package(&self, name: &str) -> bool {
        let count = self.packages.get(name);
        record_held(TableName::PythonPackages, name, count);
        count.is_some()
    }

    /// Whether a selected module is named `root` or lies in a package named `root`.
    pub(in crate::static_resolution) fn declares_root(&self, root: &str) -> bool {
        self.names_module(root) || self.names_package(root)
    }

    /// The stub a type checker reads for the runtime file at `path`.
    pub(in crate::static_resolution) fn stub(&self, path: &str) -> Option<&str> {
        let stub = self.stubs.get(path);
        record_lookup(TableName::PythonStubs, path, stub);
        stub.map(|stub| &**stub)
    }

    pub(in crate::static_resolution) fn same_module(&self, left: &str, right: &str) -> bool {
        left == right || self.stub(left) == Some(right) || self.stub(right) == Some(left)
    }

    pub(in crate::static_resolution) fn deferred(&self, path: &str, function: &str) -> bool {
        let held = self.deferred.get(&(path.to_owned(), function.to_owned()));
        record_held(TableName::PythonDeferred, &(path, function), held);
        held.is_some()
    }

    fn deferred_writers(
        &self,
        work: &mut Work,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> BTreeSet<(String, String)> {
        // Only callers that can reach a writer matter. First walk backwards
        // to module bodies, then propagate their reachability through this
        // subgraph. Cyclic functions without a module caller stay deferred.
        let mut pending = Vec::new();
        for writer in &self.callers.writers {
            if cancelled() {
                return BTreeSet::new();
            }
            pending.push(writer);
        }
        let mut visited = BTreeSet::new();
        let mut next = BTreeMap::<&Function, Vec<&Function>>::new();
        let mut active = Vec::new();
        while let Some(target) = pending.pop() {
            if cancelled() {
                return BTreeSet::new();
            }
            work.charge();
            if !visited.insert(target) {
                continue;
            }
            if let Some(callers) = self.callers.incoming.get(target) {
                for caller in callers.iter() {
                    if cancelled() {
                        return BTreeSet::new();
                    }
                    if caller.1.is_empty() {
                        active.push(target);
                    } else {
                        next.entry(caller).or_default().push(target);
                        pending.push(caller);
                    }
                }
            }
        }
        while let Some(caller) = active.pop() {
            if cancelled() {
                return BTreeSet::new();
            }
            work.charge();
            if visited.remove(&caller)
                && let Some(targets) = next.remove(&caller)
            {
                active.extend(targets);
            }
        }
        visited
            .into_iter()
            .filter(|key| self.callers.writers.contains(*key))
            .map(|(path, name)| (path.to_string(), name.to_string()))
            .collect()
    }

    fn replace_deferred(
        &mut self,
        next: BTreeSet<(String, String)>,
        changed: &mut Option<ChangedRows>,
    ) {
        for key in self.deferred.symmetric_difference(&next) {
            state(
                changed,
                TableName::PythonDeferred,
                key,
                self.deferred.contains(key).then_some(&()),
                next.contains(key).then_some(&()),
            );
        }
        let bytes = |rows: &BTreeSet<(String, String)>| {
            rows.iter()
                .map(|(path, name)| {
                    path.len() + name.len() + ENTRY_BYTES + std::mem::size_of::<(String, String)>()
                })
                .sum()
        };
        self.recharge(bytes(&self.deferred), bytes(&next));
        self.deferred = next;
    }

    /// Whether any file writes to a member named `name` through a receiver that has to be
    /// looked up. A method that writes through its own receiver writes to an instance, which
    /// is no module and no class.
    pub(in crate::static_resolution) fn writes_to(&self, name: &str) -> bool {
        let writers = self.writers.get(name);
        record_held(TableName::PythonWrites, name, writers);
        writers.is_some()
    }

    /// Every write to a member named `name` through a receiver that has to be looked up: its
    /// file and the range of the receiver. The ranges are positions, so each file the caller
    /// gets to is recorded.
    pub(in crate::static_resolution) fn writes<'rows>(
        &'rows self,
        name: &'rows str,
    ) -> impl Iterator<Item = (&'rows str, ByteRange)> {
        let writers = self.writers.get(name);
        record_lookup(TableName::PythonWrites, name, writers);
        writers
            .into_iter()
            .flat_map(|paths| paths.iter())
            .flat_map(move |path| {
                record_file(path);
                let file = self.files.get(&**path);
                let members = file.map_or(&[][..], |rows| rows.writes.as_slice());
                let start = members.partition_point(|(written, _)| **written < *name);
                let end = members.partition_point(|(written, _)| **written <= *name);
                members[start..end]
                    .iter()
                    .map(move |(_, receiver)| (&**path, *receiver))
            })
    }

    /// Whether the methods of any class write to a member named `name` through their own
    /// receiver.
    pub(in crate::static_resolution) fn names_instance_write(&self, name: &str) -> bool {
        let count = self.instance_write_names.get(name);
        record_held(TableName::PythonInstanceWriteNames, name, count);
        count.is_some()
    }

    /// Whether the methods of the class `class` of the file at `path` write to `name` through
    /// their own receiver.
    pub(in crate::static_resolution) fn writes_instance(
        &self,
        path: &str,
        class: &str,
        name: &str,
    ) -> bool {
        let rows = self.files.get(path);
        let write = rows.and_then(|rows| class_row(&rows.instance_writes, class, name));
        record_held(TableName::PythonInstanceWrites, &(path, class, name), write);
        write.is_some()
    }

    /// Whether any class declares a member named `name`.
    pub(in crate::static_resolution) fn names_member(&self, name: &str) -> bool {
        if !self.states(Chain::Imports) {
            return false;
        }
        let count = self.member_names.get(name);
        record_held(TableName::PythonMemberNames, name, count);
        count.is_some()
    }

    /// Whether the class `class` of the file at `path` declares `name`.
    pub(in crate::static_resolution) fn declares(
        &self,
        path: &str,
        class: &str,
        name: &str,
    ) -> bool {
        if !self.states(Chain::Imports) {
            return false;
        }
        let rows = self.files.get(path);
        let member = rows.and_then(|rows| class_row(&rows.members, class, name));
        record_held(TableName::PythonMembers, &(path, class, name), member);
        member.is_some()
    }

    /// The last name the imports of `name` in the file at `path` lead to, which is the name
    /// itself where it is not imported. `None` where the imports form a cycle.
    pub(in crate::static_resolution) fn follow<'rows>(
        &'rows self,
        path: &'rows str,
        name: &'rows str,
    ) -> Option<(&'rows str, &'rows str)> {
        let mut at = (path, name);
        let mut visited = BTreeSet::new();
        let mut scratch = crate::resolution_budget::Scratch::new();
        while let Some(next) = self.imported(at.0, at.1) {
            scratch.reserve(3 * size_of::<(&str, &str)>(), path, name)?;
            if !visited.insert(at) {
                return None;
            }
            at = next;
        }
        Some(at)
    }

    /// Whether a name is imported at all is stated by its own file, so for a name without a
    /// row that file is asked.
    fn imported(&self, path: &str, name: &str) -> Option<(&str, &str)> {
        if !self.states(Chain::Imports) {
            return None;
        }
        let links = self.imports.get(path).map_or(&[][..], |links| &**links);
        let Ok(at) = links.binary_search_by(|link| (*link.name).cmp(name)) else {
            record_name(path, name);
            return None;
        };
        record_lookup(TableName::PythonImports, &(path, name), Some(&links[at]));
        let (path, name) = links[at].target.as_ref()?;
        Some((&**path, &**name))
    }

    /// The bases the class `class` of the file at `path` names. Which classes a file
    /// declares is stated by the file, so for an unknown class it is asked.
    pub(in crate::static_resolution) fn class_bases(
        &self,
        path: &str,
        class: &str,
    ) -> Option<&ClassBases> {
        if !self.states(Chain::Bases) {
            return None;
        }
        let classes = self.bases.get(path).map_or(&[][..], |classes| &**classes);
        let Ok(at) = classes.binary_search_by(|held| (*held.class).cmp(class)) else {
            record_name(path, class);
            return None;
        };
        let bases = &classes[at];
        record_lookup(TableName::PythonClassOrders, &(path, class), Some(bases));
        Some(bases)
    }

    /// The class the module alias `name` of the file at `path` holds, through any further
    /// aliases. Every name on the way is recorded, also the one without a row that ends it.
    pub(in crate::static_resolution) fn alias_class<'rows>(
        &'rows self,
        path: &'rows str,
        name: &'rows str,
    ) -> Option<&'rows AliasTarget> {
        if !self.states(Chain::Aliases) {
            return None;
        }
        let (mut path, mut name) = (path, name);
        let mut visited = BTreeSet::new();
        let mut scratch = crate::resolution_budget::Scratch::new();
        loop {
            scratch.reserve(3 * size_of::<(&str, &str)>(), path, name)?;
            let aliases = self.aliases.get(path).map_or(&[][..], |aliases| &**aliases);
            let found = aliases.binary_search_by(|alias| (*alias.name).cmp(name));
            let alias = found.ok().map(|at| &aliases[at]);
            record_lookup(TableName::PythonAliases, &(path, name), alias);
            let target = &alias?.target;
            if !target.leads_on {
                return Some(target);
            }
            if !visited.insert((path, name)) {
                return None;
            }
            path = &target.path;
            name = &target.qualified_name;
        }
    }

    /// Puts the rows a file states on its own in place of its earlier ones.
    fn replace_file(
        &mut self,
        path: &Arc<str>,
        rows: Option<FileRows>,
        changed: &mut Option<ChangedRows>,
    ) {
        let after = rows.map(Arc::new);
        let before = match &after {
            Some(rows) => self.files.insert(Arc::clone(path), Arc::clone(rows)),
            None => self.files.remove(&**path),
        };
        let none = FileRows::default();
        let old = before.as_deref().unwrap_or(&none);
        let new = after.as_deref().unwrap_or(&none);
        self.recharge(
            before.as_ref().map_or(0, |rows| rows.bytes(path)),
            after.as_ref().map_or(0, |rows| rows.bytes(path)),
        );
        if old.module != new.module {
            if let Some(module) = &old.module {
                self.place(path, module, false, changed);
            }
            if let Some(module) = &new.module {
                self.place(path, module, true, changed);
            }
        }
        self.bytes = replace_class_rows(
            &mut self.member_names,
            self.bytes,
            (TableName::PythonMembers, TableName::PythonMemberNames),
            path,
            (&old.members, &new.members),
            changed,
        );
        self.bytes = replace_class_rows(
            &mut self.instance_write_names,
            self.bytes,
            (
                TableName::PythonInstanceWrites,
                TableName::PythonInstanceWriteNames,
            ),
            path,
            (&old.instance_writes, &new.instance_writes),
            changed,
        );
        let names = |rows: &FileRows| {
            let names = rows.writes.iter().map(|(name, _)| name.clone());
            names.collect::<BTreeSet<_>>()
        };
        let (old, new) = (names(old), names(new));
        for name in old.symmetric_difference(&new) {
            self.set_writer(path, name, new.contains(name), changed);
        }
    }

    /// Adds or takes out one file of a module name.
    fn place(
        &mut self,
        path: &Arc<str>,
        file: &ModuleFile,
        added: bool,
        changed: &mut Option<ChangedRows>,
    ) {
        let name = &*file.name;
        let before = self.modules.get(name).cloned();
        let mut after = before.clone().unwrap_or_default();
        after.files.retain(|held| held.path != *path);
        if added {
            let at = after.files.partition_point(|held| held.path < *path);
            let placed = Placed {
                path: Arc::clone(path),
                root: Arc::from(&*file.root),
                package: file.package,
                stub: file.stub,
            };
            after.files.insert(at, placed);
        }
        after.select();
        let after = (!after.files.is_empty()).then_some(after);
        if let Some(module) = &after {
            self.modules.insert(Arc::from(name), module.clone());
        } else {
            self.modules.remove(name);
        }
        if before.is_some() != after.is_some() {
            let mut package = name;
            while let Some(end) = package.rfind('.') {
                package = &package[..end];
                self.bytes = count(
                    &mut self.packages,
                    self.bytes,
                    (TableName::PythonPackages, package),
                    after.is_some(),
                    changed,
                );
            }
        }
        let selected = |module: &Option<Module>| {
            let module = module.as_ref()?;
            Some(module.path.as_deref().map(str::to_owned))
        };
        if let Some(changed) = changed.as_mut() {
            let (before, after) = (selected(&before), selected(&after));
            changed.state(
                TableName::PythonModules,
                name,
                before.as_ref().map(|path| path as &dyn Row),
                after.as_ref().map(|path| path as &dyn Row),
            );
        }
        let stub = |module: &Option<Module>| {
            let module = module.as_ref()?;
            Some((module.path.clone()?, module.checked.clone()?))
        };
        let (before, after) = (stub(&before), stub(&after));
        if before == after {
            return;
        }
        if let Some((runtime, checked)) = before {
            self.stubs.remove(&*runtime);
            if let Some(changed) = changed.as_mut() {
                let row = &*checked;
                changed.state(TableName::PythonStubs, &*runtime, Some(&row), None);
            }
        }
        if let Some((runtime, checked)) = after {
            if let Some(changed) = changed.as_mut() {
                let row = &*checked;
                changed.state(TableName::PythonStubs, &*runtime, None, Some(&row));
            }
            self.stubs.insert(runtime, checked);
        }
    }

    /// Adds or takes out one file with a write to the member `name` whose receiver has to be
    /// looked up.
    fn set_writer(
        &mut self,
        path: &Arc<str>,
        name: &str,
        added: bool,
        changed: &mut Option<ChangedRows>,
    ) {
        let before = changed
            .as_ref()
            .and_then(|_| self.writers.get(name).cloned());
        if self.writers.get(name).is_none() {
            self.writers.insert(Arc::from(name), Arc::default());
            self.recharge(0, name.len() + ENTRY_BYTES);
        }
        let mut empty = false;
        if let Some(paths) = self.writers.get_mut(name) {
            let paths = Arc::make_mut(paths);
            let held = paths.len();
            match (paths.binary_search(path), added) {
                (Err(at), true) => paths.insert(at, Arc::clone(path)),
                (Ok(at), false) => {
                    paths.remove(at);
                }
                (Ok(_), true) | (Err(_), false) => {}
            }
            let now = paths.len();
            empty = now == 0;
            let one = std::mem::size_of::<Arc<str>>();
            self.recharge(held * one, now * one);
        }
        if empty {
            self.writers.remove(name);
            self.recharge(name.len() + ENTRY_BYTES, 0);
        }
        if changed.is_some() {
            let after = self.writers.get(name).map(|paths| Writers(paths));
            let before = before.as_ref().map(|paths| Writers(paths));
            let table = TableName::PythonWrites;
            state(changed, table, name, before.as_ref(), after.as_ref());
        }
    }

    /// Puts what a step states in place of what the same step stated before.
    fn replace_chain(
        &mut self,
        path: &Arc<str>,
        stated: Stated,
        changed: &mut Option<ChangedRows>,
    ) {
        let (before, after) = match stated {
            Stated::Calls(rows) => {
                let (before, after) = replace(&mut self.calls, path, rows);
                if before != after {
                    self.calls_changed = true;
                    let previous = self.callers.bytes;
                    self.callers.update(path, &before, false);
                    self.callers.update(path, &after, true);
                    self.recharge(previous, self.callers.bytes);
                }
                (bytes(&before), bytes(&after))
            }
            Stated::Imports(links) => {
                let (before, after) = replace(&mut self.imports, path, links);
                let order = |left: &Link, right: &Link| left.name.cmp(&right.name);
                differences(&before, &after, order, |before, after| {
                    if let Some(link) = before.or(after) {
                        let key = (&**path, &*link.name);
                        state(changed, TableName::PythonImports, &key, before, after);
                    }
                });
                (bytes(&before), bytes(&after))
            }
            Stated::Bases(classes) => {
                let (before, after) = replace(&mut self.bases, path, classes);
                let order = |left: &ClassBases, right: &ClassBases| left.class.cmp(&right.class);
                differences(&before, &after, order, |before, after| {
                    if let Some(class) = before.or(after) {
                        let key = (&**path, &*class.class);
                        state(changed, TableName::PythonClassOrders, &key, before, after);
                    }
                });
                (bytes(&before), bytes(&after))
            }
            Stated::Aliases(aliases) => {
                let (before, after) = replace(&mut self.aliases, path, aliases);
                let order = |left: &Alias, right: &Alias| left.name.cmp(&right.name);
                differences(&before, &after, order, |before, after| {
                    if let Some(alias) = before.or(after) {
                        let key = (&**path, &*alias.name);
                        state(changed, TableName::PythonAliases, &key, before, after);
                    }
                });
                (bytes(&before), bytes(&after))
            }
        };
        self.recharge(before, after);
    }

    /// Puts the distributions of the manifests in place of the earlier ones.
    fn replace_owners(&mut self, owners: PythonOwners, changed: &mut Option<ChangedRows>) {
        let held = &self.owners;
        for root in held.installed.keys().chain(owners.installed.keys()) {
            let before = held.installed.get(root);
            let after = owners.installed.get(root);
            if before != after {
                state(
                    changed,
                    TableName::PythonInstalledRoots,
                    root.as_str(),
                    before,
                    after,
                );
            }
        }
        for (table, before, after) in [
            (
                TableName::PythonDistributions,
                &held.selected,
                &owners.selected,
            ),
            (
                TableName::PythonForeignDistributions,
                &held.foreign,
                &owners.foreign,
            ),
        ] {
            for name in before.symmetric_difference(after) {
                let row = |names: &BTreeSet<String>| names.contains(name).then_some(&());
                state(changed, table, name.as_str(), row(before), row(after));
            }
        }
        let (before, after) = (held.bytes(), owners.bytes());
        self.recharge(before, after);
        self.owners = owners;
    }

    const fn recharge(&mut self, before: usize, after: usize) {
        self.bytes = self.bytes.saturating_sub(before).saturating_add(after);
    }
}

impl FileRows {
    fn bytes(&self, path: &str) -> usize {
        // The table of modules holds the name, the root and the path once more.
        let module = self.module.as_ref().map_or(0, |module| {
            2 * (module.name.len() + module.root.len()) + 2 * ENTRY_BYTES
        });
        let writes = self.writes.iter().map(|(name, _)| name.len());
        let members = self.members.iter().chain(&self.instance_writes);
        let members = members.map(|(_, name)| name.len());
        writes
            .chain(members)
            .fold(module, usize::saturating_add)
            .saturating_add(std::mem::size_of_val(self.writes.as_slice()))
            .saturating_add(std::mem::size_of_val(self.members.as_slice()))
            .saturating_add(std::mem::size_of_val(self.instance_writes.as_slice()))
            .saturating_add(path.len() + ENTRY_BYTES + std::mem::size_of::<Self>())
    }
}

/// A row of a chain, for the budget.
trait ChainRow {
    fn heap_bytes(&self) -> usize;
}

impl ChainRow for Link {
    fn heap_bytes(&self) -> usize {
        let target = self.target.as_ref();
        self.name.len() + target.map_or(0, |(path, name)| path.len() + name.len())
    }
}

impl ChainRow for ClassBases {
    fn heap_bytes(&self) -> usize {
        let declared = self.bases.iter().map(|base| match base {
            Some(Base::Declared(path, name)) => path.len() + name.len(),
            _ => 0,
        });
        self.class.len() + std::mem::size_of_val(self.bases.as_slice()) + declared.sum::<usize>()
    }
}

impl ChainRow for Alias {
    fn heap_bytes(&self) -> usize {
        self.name.len() + self.target.path.len() + self.target.qualified_name.len()
    }
}

/// The bytes the rows of one file take in the table of a chain.
fn bytes<R: ChainRow>(rows: &[R]) -> usize {
    if rows.is_empty() {
        return 0;
    }
    let heap = rows.iter().map(ChainRow::heap_bytes).sum::<usize>();
    ENTRY_BYTES + std::mem::size_of_val(rows) + heap
}

/// Puts the rows of one file in place of its earlier ones and returns both.
fn replace<R>(
    table: &mut SharedMap<Arc<str>, Arc<[R]>>,
    path: &Arc<str>,
    rows: Vec<R>,
) -> (Arc<[R]>, Arc<[R]>) {
    let after = Arc::<[R]>::from(rows);
    let before = if after.is_empty() {
        table.remove(&**path)
    } else {
        table.insert(Arc::clone(path), Arc::clone(&after))
    };
    (before.unwrap_or_else(|| Arc::from(Vec::new())), after)
}

/// Walks two lists in the same order side by side, and hands over each key with its row in
/// the one and in the other.
fn differences<R>(
    before: &[R],
    after: &[R],
    order: impl Fn(&R, &R) -> Ordering,
    mut state: impl FnMut(Option<&R>, Option<&R>),
) {
    let (mut before, mut after) = (before.iter().peekable(), after.iter().peekable());
    let budget = crate::ResolutionBudget::current();
    while budget.ready().is_some() {
        let next = match (before.peek(), after.peek()) {
            (None, None) => return,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(old), Some(new)) => order(old, new),
        };
        match next {
            Ordering::Less => state(before.next(), None),
            Ordering::Equal => state(before.next(), after.next()),
            Ordering::Greater => state(None, after.next()),
        }
    }
}

fn state<Q: Asked + ?Sized, R: Row>(
    changed: &mut Option<ChangedRows>,
    table: TableName,
    key: &Q,
    before: Option<&R>,
    after: Option<&R>,
) {
    if let Some(changed) = changed.as_mut() {
        changed.state(
            table,
            key,
            before.map(|row| row as &dyn Row),
            after.map(|row| row as &dyn Row),
        );
    }
}

/// The row of a member of a class among rows in order.
fn class_row<'rows>(
    rows: &'rows [(Arc<str>, Box<str>)],
    class: &str,
    name: &str,
) -> Option<&'rows (Arc<str>, Box<str>)> {
    let order = |held: &(Arc<str>, Box<str>)| (&*held.0, &*held.1).cmp(&(class, name));
    let at = rows.binary_search_by(order).ok()?;
    rows.get(at)
}

/// A class and the name of one of its members.
type ClassMember = (Arc<str>, Box<str>);

/// Lists the members of the classes of one file that came or went, and counts their names.
/// Returns the bytes of the tables after it.
fn replace_class_rows(
    names: &mut SharedMap<Arc<str>, usize>,
    mut bytes: usize,
    (rows_table, names_table): (TableName, TableName),
    path: &str,
    (before, after): (&[ClassMember], &[ClassMember]),
    changed: &mut Option<ChangedRows>,
) -> usize {
    differences(before, after, Ord::cmp, |before, after| {
        if before.is_some() == after.is_some() {
            return;
        }
        let Some((class, name)) = before.or(after) else {
            return;
        };
        let held = |row: Option<_>| row.map(|_| &());
        let key = (path, &**class, &**name);
        state(changed, rows_table, &key, held(before), held(after));
        bytes = count(
            names,
            bytes,
            (names_table, &**name),
            after.is_some(),
            changed,
        );
    });
    bytes
}

/// Counts one more or one less file or class that states a name, and lists the name when the
/// first came or the last went. Returns the bytes of the tables after it.
fn count(
    names: &mut SharedMap<Arc<str>, usize>,
    bytes: usize,
    (table, name): (TableName, &str),
    added: bool,
    changed: &mut Option<ChangedRows>,
) -> usize {
    let before = names.get(name).copied().unwrap_or(0);
    let after = if added {
        before.saturating_add(1)
    } else {
        before.saturating_sub(1)
    };
    if after == before {
        return bytes;
    }
    if before == 0 || after == 0 {
        let held = |count: usize| (count != 0).then_some(&());
        state(changed, table, name, held(before), held(after));
    }
    let entry = name.len() + ENTRY_BYTES;
    if after == 0 {
        names.remove(name);
        return bytes.saturating_sub(entry);
    }
    if let Some(held) = names.get_mut(name) {
        *held = after;
        return bytes;
    }
    names.insert(Arc::from(name), after);
    bytes.saturating_add(entry)
}

/// Runs `run` over every item on the worker pool; the results keep the order of the items.
fn each<T: Sync, R: Send>(items: &[T], run: impl Fn(&T) -> R + Send + Sync) -> Vec<R> {
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
        let budget = crate::ResolutionBudget::current();
        items
            .par_iter()
            .map(|item| budget.enter(|| run(item)))
            .collect()
    }
    #[cfg(not(feature = "parallel"))]
    {
        items.iter().map(run).collect()
    }
}

/// The Python files a publication takes in anew, and those it no longer has.
struct Touched {
    present: BTreeSet<ProjectPath>,
    gone: BTreeSet<ProjectPath>,
}

impl Touched {
    fn of(
        index: &Index<'_>,
        prior: Option<&PythonTables>,
        changed: &BTreeSet<ProjectPath>,
    ) -> Self {
        let Some(prior) = prior else {
            let files = index.files.0.values();
            let python = files.filter(|file| file.language == Some(ShippedLanguage::Python));
            return Self {
                present: python.map(|file| file.document.path.clone()).collect(),
                gone: BTreeSet::new(),
            };
        };
        let mut touched = Self {
            present: BTreeSet::new(),
            gone: BTreeSet::new(),
        };
        for path in changed {
            let file = index.files.0.get(path.as_str());
            if file.is_some_and(|file| file.language == Some(ShippedLanguage::Python)) {
                touched.present.insert(path.clone());
            } else if prior.files.get(path.as_str()).is_some() {
                touched.gone.insert(path.clone());
            }
        }
        touched
    }

    /// The files whose step for `chain` can state something else: the changed ones, and
    /// those that read a changed row or something of a changed file that is not as it was.
    ///
    /// No row of a chain holds a place of another file, so what is only moved leaves it.
    fn due(
        &self,
        chain: Chain,
        tables: &PythonTables,
        askers: &Askers,
        (shifted, edited): (
            &BTreeMap<ProjectPath, ShiftedFile>,
            &BTreeMap<ProjectPath, EditedFile>,
        ),
        changed: Option<&ChangedRows>,
    ) -> Vec<ProjectPath> {
        let mut due = self.present.clone();
        if let Some(changed) = changed {
            let alike = ReadAlike::python(shifted, edited);
            let changed_files = self.present.iter().chain(&self.gone);
            let mut numbers = alike.readers(None, askers, changed_files).again;
            numbers.extend(askers.of_rows(changed, |_, _| None));
            let step = chain.step();
            let readers = numbers
                .into_iter()
                .filter_map(|number| askers.name(number))
                .filter(|asker| asker.step == step)
                .map(|asker| &asker.path);
            let unlisted = tables.unlisted.iter();
            let unlisted = unlisted
                .filter(|(held, _)| *held == chain)
                .map(|(_, path)| path);
            due.extend(readers.chain(unlisted).cloned());
        }
        due.retain(|path| !self.gone.contains(path));
        due.into_iter().collect()
    }
}

/// Fills the Python tables of `index`: from those of `previous` and the changed files, or
/// from every file without them. What the steps asked is registered in `succession`.
#[rift_tracing::timed("analysis.static_python_tables", component = "analysis")]
pub(in crate::static_resolution) fn prepare(
    index: &mut Index<'_>,
    previous: Option<&StaticReplay>,
    succession: &mut Succession,
    work: &mut Work,
    cancelled: &(dyn Fn() -> bool + Sync),
) {
    let owners = index.owners.python_owners();
    let prior = previous
        .and_then(|previous| previous.python.as_ref())
        .filter(|prior| prior.owners.owner == owners.owner);
    let touched = Touched::of(index, prior.map(|prior| &**prior), &succession.changed);
    let mut changed = prior.map(|_| ChangedRows::default());
    if let Some(prior) = prior
        && touched.present.is_empty()
        && touched.gone.is_empty()
        && !prior.limited
        && prior.owners == owners
    {
        index.python = Arc::clone(prior);
        succession.python = Some(PythonSuccession {
            tables: Arc::clone(prior),
            changed,
            steps: 0,
        });
        return;
    }
    if prior.is_none() {
        forget_steps(&mut succession.askers);
    }
    let mut tables = prior.map_or_else(PythonTables::default, |prior| PythonTables::clone(prior));
    tables.stated = None;
    // When a refused call fits again its reachability can change even if
    // it has no target. Reevaluate the deferred writers in that case too.
    tables.calls_changed = tables.limited;
    tables.limited = false;
    tables.replace_owners(owners, &mut changed);
    let present = touched
        .present
        .iter()
        .filter_map(|path| index.files.0.get(path.as_str()))
        .collect::<Vec<_>>();
    let rows = each(&present, |file| file_rows(file));
    for (file, rows) in present.iter().zip(rows) {
        work.charge();
        let path = Arc::from(file.document.path.as_str());
        tables.replace_file(&path, Some(rows), &mut changed);
    }
    for path in &touched.gone {
        tables.replace_file(&Arc::from(path.as_str()), None, &mut changed);
    }
    index.python = Arc::new(tables);
    let mut steps = 0;
    for chain in Chain::ALL {
        if cancelled() {
            return;
        }
        if chain == Chain::Calls && index.python.writers.len() == 0 {
            let tables = Arc::make_mut(&mut index.python);
            if tables.calls.len() != 0 {
                let held = tables
                    .calls
                    .parts()
                    .iter()
                    .flat_map(|part| part.iter())
                    .map(|(_, _, rows)| bytes(rows))
                    .sum();
                tables.recharge(held, 0);
                tables.recharge(tables.callers.bytes, 0);
                tables.callers = Callers::default();
                tables.calls = SharedMap::default();
                tables.calls_changed = true;
            }
            continue;
        }
        if chain == Chain::Bases && (index.python.calls_changed || index.python.limited) {
            // An unanswered call cannot prove that a writer is unreachable.
            let deferred = if index.python.limited || index.python.writers.len() == 0 {
                BTreeSet::new()
            } else {
                index.python.deferred_writers(work, cancelled)
            };
            Arc::make_mut(&mut index.python).replace_deferred(deferred, &mut changed);
        }
        let all;
        let due =
            if chain == Chain::Calls && prior.is_some_and(|previous| previous.writers.len() == 0) {
                all = Touched::of(index, None, &succession.changed);
                &all
            } else {
                &touched
            };
        steps += state_chain(chain, due, index, succession, &mut changed, work, cancelled);
    }
    succession.python = Some(PythonSuccession {
        tables: Arc::clone(&index.python),
        changed,
        steps,
    });
}

/// Runs the steps of one chain that can state something else, and puts their rows in place.
/// Returns how many ran.
fn state_chain(
    chain: Chain,
    touched: &Touched,
    index: &mut Index<'_>,
    succession: &mut Succession,
    changed: &mut Option<ChangedRows>,
    work: &mut Work,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> usize {
    let alike = (&succession.shifted, &succession.edited);
    let due = touched.due(
        chain,
        &index.python,
        &succession.askers,
        alike,
        changed.as_ref(),
    );
    let askers = &mut succession.askers;
    let results = {
        let interned = Arc::new(Interned::beside(askers));
        let index = &*index;
        each(&due, |path| {
            let file = index.files.0.get(path.as_str())?;
            let run = || {
                let mut work = Work::new();
                let stated = match chain {
                    Chain::Calls => {
                        Stated::Calls(index.python_invocations(file, &mut work, cancelled))
                    }
                    Chain::Imports => Stated::Imports(index.python_links(file, &mut work)),
                    Chain::Bases => Stated::Bases(index.python_bases(file, &mut work)),
                    Chain::Aliases => Stated::Aliases(index.python_alias_links(file, &mut work)),
                };
                (stated, work.used)
            };
            let attempt = crate::resolution_budget::Lookup::start();
            let ((stated, used), questions) = record_placeless_step(path.as_str(), &interned, run);
            // These steps read no declaration in the graph. One that did would not be
            // selected by a change there, so it counts as a step without a list.
            let graph = |question: &Arc<Question>| {
                matches!(**question, Question::Unit(_) | Question::Unplaced(_))
            };
            let questions = questions.filter(|questions| !questions.as_slice().iter().any(graph));
            Some((stated, used, questions, attempt.out_of_memory()))
        })
    };
    let tables = Arc::make_mut(&mut index.python);
    let asker = |path: &ProjectPath| Asker {
        path: path.clone(),
        step: chain.step(),
    };
    for (path, result) in due.iter().zip(results) {
        let Some((stated, used, questions, limited)) = result else {
            continue;
        };
        tables.limited |= limited;
        work.used = work.used.saturating_add(used);
        tables.replace_chain(&Arc::from(path.as_str()), stated, changed);
        if let Some(questions) = questions.filter(|_| !limited) {
            tables.unlisted.remove(&(chain, path.clone()));
            askers.register(&asker(path), questions);
        } else {
            tables.unlisted.insert((chain, path.clone()));
            askers.forget(&asker(path));
        }
    }
    for path in &touched.gone {
        tables.replace_chain(&Arc::from(path.as_str()), Stated::nothing(chain), changed);
        tables.unlisted.remove(&(chain, path.clone()));
        askers.forget(&asker(path));
    }
    tables.stated = Some(chain);
    due.len()
}

/// Takes out every step of a Python table, for tables that are built anew.
fn forget_steps(askers: &mut Askers) {
    let steps = Chain::ALL.map(Chain::step);
    let held = askers
        .every()
        .filter_map(|number| askers.name(number))
        .filter(|asker| steps.contains(&asker.step))
        .cloned()
        .collect::<Vec<_>>();
    for asker in held {
        askers.forget(&asker);
    }
}

#[test]
fn traversal_stops_before_visiting_cancelled_writers() {
    let mut tables = PythonTables::default();
    tables.replace_chain(
        &Arc::from("patch.py"),
        Stated::Calls(vec![Invocation::Writer("inject".into())]),
        &mut None,
    );
    let mut work = Work::new();
    assert!(tables.deferred_writers(&mut work, &|| true).is_empty());
    assert_eq!(work.used, 0);
    assert_eq!(tables.deferred_writers(&mut work, &|| false).len(), 1);
    assert!(work.used > 0);
}

#[test]
fn unrelated_calls_do_not_enter_the_writer_traversal() {
    let mut tables = PythonTables::default();
    let path: Arc<str> = Arc::from("patch.py");
    let call = |caller: &str, target: &str| {
        Invocation::Call(caller.into(), "patch.py".into(), target.into())
    };
    let rows = || {
        vec![
            Invocation::Writer("inject".into()),
            call("inject", "run"),
            call("run", "inject"),
        ]
    };
    tables.replace_chain(&path, Stated::Calls(rows()), &mut None);
    let mut work = Work::new();
    assert_eq!(tables.deferred_writers(&mut work, &|| false).len(), 1);
    let unrelated = (0..1000).map(|i| call("", &i.to_string())).collect();
    tables.replace_chain(&Arc::from("other.py"), Stated::Calls(unrelated), &mut None);
    let mut edited = Work::new();
    assert_eq!(tables.deferred_writers(&mut edited, &|| false).len(), 1);
    assert_eq!(work.used, edited.used);
    let mut invoked = rows();
    invoked.push(call("", "run"));
    tables.replace_chain(&path, Stated::Calls(invoked), &mut None);
    assert!(tables.deferred_writers(&mut edited, &|| false).is_empty());
    tables.replace_chain(&path, Stated::Calls(rows()), &mut None);
    assert_eq!(tables.deferred_writers(&mut edited, &|| false).len(), 1);
}
