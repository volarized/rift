//! The tables the recorded steps read, and the questions a step puts to them.
//!
//! A [`Table`] keeps its rows private, so a step reads one only through a lookup that is
//! recorded, misses included. A row is compared by the declarations it names, not by their
//! positions: a declaration is its file, its name and its ordinal there. A step that reads
//! more of a declaration than that, its text, its facts or its position, records it with
//! [`record_declaration`], and one that reads more of the file with [`record_declarations`].

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, btree_map};
use std::ops::Bound;
use std::sync::{Arc, PoisonError, RwLock};

use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::SymbolKind;
use rift_syntax::{DocumentPlacement, ShippedLanguage, SyntaxSymbol};

use super::super::Target;
use super::askers::{Askers, Form, Question, Stage};
use super::packages::PackageQuestion;
use super::{READS, reads, record_file};

/// One step can put this many distinct questions to the tables. A step with more keeps no
/// list of them.
pub(super) const QUESTIONS_MAX: usize = 16_384;

/// Workers share the questions of one publication through this many locks.
const SHARDS: usize = 16;

/// The tables whose rows more than one file decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::static_resolution) enum TableName {
    JvmDeclarations,
    Files,
    Values,
    ConstantsAndStatics,
    Types,
    StructuralTypes,
    Methods,
    Members,
    Fields,
    ExportedMacros,
    FieldTypes,
    ContextFieldTypes,
    ReturnOwners,
    SharedReturnOwners,
    ContextReturnOwners,
    LocalDeref,
    Referents,
    /// The implementation owners `&T` and `&mut T` of a type `T`, by that type.
    ReferenceOwners,
    TraitImplementations,
    AdditionalTraits,
    PointerTraits,
    Guarded,
    ConditionalModules,
    InactiveModules,
    Bases,
    Modules,
    Imports,
    /// Whether the configuration admits a `mod` item. No table holds it.
    ModuleAdmission,
    CrateRoots,
    CrateKeys,
    CrateContexts,
    /// The crates that link a local crate.
    LinkingCrates,
    /// The local crate each crate links under a name.
    CrateDependencies,
    /// The registry package a manifest directory gives a dependency name.
    CargoPackages,
    /// The declaration that stands for the root of the selected library, under one key.
    LibraryRoot,
    /// The file a module name selects.
    PythonModules,
    /// The names a module lies below.
    PythonPackages,
    /// The stub a type checker reads for a runtime file.
    PythonStubs,
    /// Where the imports of a name in a module lead.
    PythonImports,
    /// The class an unchanged module alias holds.
    PythonAliases,
    PythonMembers,
    PythonMemberNames,
    PythonClassOrders,
    /// The writes to a member through a receiver that has to be looked up, by the member's
    /// name.
    PythonWrites,
    PythonDeferred,
    /// The members the methods of a class write through their own receiver.
    PythonInstanceWrites,
    PythonInstanceWriteNames,
    /// The distributions a manifest selects from the package registry.
    PythonDistributions,
    PythonInstalledRoots,
    /// The distributions a manifest selects from another source.
    PythonForeignDistributions,
}

/// The tables the files of one group of languages fill and read. A step reads only those of
/// the language of its file, so a changed row of another group never concerns it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::static_resolution) enum TableGroup {
    Jvm,
    EcmaScript,
    Rust,
    Python,
}

impl TableGroup {
    pub(super) fn of(language: ShippedLanguage) -> Option<Self> {
        match language {
            ShippedLanguage::Java | ShippedLanguage::Kotlin | ShippedLanguage::KotlinScript => {
                Some(Self::Jvm)
            }
            ShippedLanguage::Rust => Some(Self::Rust),
            ShippedLanguage::Python => Some(Self::Python),
            _ => language.is_ecmascript().then_some(Self::EcmaScript),
        }
    }
}

impl TableName {
    pub(super) const fn group(self) -> TableGroup {
        match self {
            Self::JvmDeclarations => TableGroup::Jvm,
            Self::Files
            | Self::Values
            | Self::ConstantsAndStatics
            | Self::Types
            | Self::StructuralTypes
            | Self::Methods
            | Self::Members
            | Self::Fields
            | Self::ExportedMacros
            | Self::FieldTypes
            | Self::ContextFieldTypes
            | Self::ReturnOwners
            | Self::SharedReturnOwners
            | Self::ContextReturnOwners
            | Self::LocalDeref
            | Self::Referents
            | Self::ReferenceOwners
            | Self::TraitImplementations
            | Self::AdditionalTraits
            | Self::PointerTraits
            | Self::Guarded
            | Self::ConditionalModules
            | Self::InactiveModules
            | Self::Bases
            | Self::Modules
            | Self::Imports
            | Self::ModuleAdmission
            | Self::CrateRoots
            | Self::CrateKeys
            | Self::CrateContexts
            | Self::LinkingCrates
            | Self::CrateDependencies
            | Self::CargoPackages
            | Self::LibraryRoot => TableGroup::Rust,
            Self::PythonModules
            | Self::PythonPackages
            | Self::PythonStubs
            | Self::PythonImports
            | Self::PythonAliases
            | Self::PythonMembers
            | Self::PythonMemberNames
            | Self::PythonClassOrders
            | Self::PythonDeferred
            | Self::PythonWrites
            | Self::PythonInstanceWrites
            | Self::PythonInstanceWriteNames
            | Self::PythonInstalledRoots
            | Self::PythonDistributions
            | Self::PythonForeignDistributions => TableGroup::Python,
        }
    }
}

/// The owned form of a table key.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(in crate::static_resolution) enum Key {
    Path(Vec<String>),
    Pair(String, String),
    /// A member of a class: the file, the class and the member.
    Member(Box<str>, Box<str>, Box<str>),
    /// The name of a crate, or its crate key.
    Name(Box<str>),
    File(Box<str>),
    /// A declaration of a file by its qualified name and its ordinal.
    Declaration(Box<str>, Box<str>, usize),
    /// The same, read in the crate of one of the placements of the file.
    PlacedDeclaration(Box<str>, Box<str>, usize, SymbolAddress),
    /// The same, read in one of the other crates that declare the file.
    ContextDeclaration(Box<str>, Box<str>, usize, usize),
    /// The same for a type, with whether it dereferences mutably.
    Wrapper(Box<str>, Box<str>, usize, bool),
}

/// A declaration as the tables name it: the path of its file, its qualified name and its
/// ordinal there. No two declarations of a file share both, and an edit beside a declaration
/// leaves its key as it is.
pub(in crate::static_resolution) type DeclarationKey<'a> = (&'a str, &'a str, usize);

/// The key of the declaration `symbol` of the file at `path`.
pub(in crate::static_resolution) fn declaration_key<'a>(
    path: &'a str,
    symbol: &'a SyntaxSymbol,
) -> DeclarationKey<'a> {
    let name = symbol.qualified_name.as_str();
    (path, name, symbol.declaration_ordinal)
}

/// A key as a lookup spells it.
pub(in crate::static_resolution) trait Asked {
    fn key(&self) -> Key;

    /// The path this key is, so that a repeated miss is found without a copy.
    fn path(&self) -> Option<&[String]> {
        None
    }
}

impl Asked for [String] {
    fn key(&self) -> Key {
        Key::Path(self.to_vec())
    }

    fn path(&self) -> Option<&[String]> {
        Some(self)
    }
}

impl Asked for Vec<String> {
    fn key(&self) -> Key {
        Key::Path(self.clone())
    }

    fn path(&self) -> Option<&[String]> {
        Some(self)
    }
}

impl Asked for (String, String) {
    fn key(&self) -> Key {
        Key::Pair(self.0.clone(), self.1.clone())
    }
}

impl Asked for (&str, &str) {
    fn key(&self) -> Key {
        Key::Pair(self.0.to_owned(), self.1.to_owned())
    }
}

impl Asked for (&str, &str, &str) {
    fn key(&self) -> Key {
        Key::Member(self.0.into(), self.1.into(), self.2.into())
    }
}

/// The name of a crate.
impl Asked for String {
    fn key(&self) -> Key {
        Key::Name(self.as_str().into())
    }
}

impl Asked for str {
    fn key(&self) -> Key {
        Key::File(self.into())
    }
}

impl Asked for DeclarationKey<'_> {
    fn key(&self) -> Key {
        Key::Declaration(self.0.into(), self.1.into(), self.2)
    }
}

impl Asked for (DeclarationKey<'_>, &SymbolAddress) {
    fn key(&self) -> Key {
        let ((path, name, ordinal), module) = *self;
        Key::PlacedDeclaration(path.into(), name.into(), ordinal, module.clone())
    }
}

impl Asked for (DeclarationKey<'_>, usize) {
    fn key(&self) -> Key {
        let ((path, name, ordinal), context) = *self;
        Key::ContextDeclaration(path.into(), name.into(), ordinal, context)
    }
}

impl Asked for (DeclarationKey<'_>, bool) {
    fn key(&self) -> Key {
        let ((path, name, ordinal), mutable) = *self;
        Key::Wrapper(path.into(), name.into(), ordinal, mutable)
    }
}

/// The categories of a declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::static_resolution) struct Kinds(Box<[SymbolKind]>);

/// A declaration without its positions: everything a pass reads of a looked-up symbol
/// before it records the declaring file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::static_resolution) struct Declared {
    path: Box<str>,
    /// The module of the placement, which tells the placements of a shared source apart.
    module: Option<SymbolAddress>,
    identity: Option<SymbolAddress>,
    qualified_name: Box<str>,
    ordinal: usize,
    name: Box<str>,
    kind: &'static str,
    kinds: Kinds,
    container: Option<Box<str>>,
    visibility: Option<Box<str>>,
    has_name: bool,
    has_body: bool,
    structural: bool,
}

/// One part of a table row, in owned form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::static_resolution) enum Cell {
    Nothing,
    Count(usize),
    Text(Box<str>),
    Declared(Box<Declared>),
}

impl Cell {
    pub(in crate::static_resolution) fn text(text: &str) -> Self {
        Self::Text(text.into())
    }

    pub(in crate::static_resolution) fn heap_bytes(&self) -> usize {
        match self {
            Self::Nothing | Self::Count(_) => 0,
            Self::Text(text) => text.len(),
            Self::Declared(declared) => {
                let address = |address: &Option<SymbolAddress>| {
                    address.as_ref().map_or(0, |address| address.as_str().len())
                };
                let text = |text: &Option<Box<str>>| text.as_ref().map_or(0, |text| text.len());
                std::mem::size_of::<Declared>()
                    .saturating_add(declared.path.len())
                    .saturating_add(address(&declared.module))
                    .saturating_add(address(&declared.identity))
                    .saturating_add(declared.qualified_name.len())
                    .saturating_add(declared.name.len())
                    .saturating_add(std::mem::size_of_val(declared.kinds.0.as_ref()))
                    .saturating_add(text(&declared.container))
                    .saturating_add(text(&declared.visibility))
            }
        }
    }
}

/// A row that can be written out as cells. Equal cells name equal rows: a list states its
/// length before its items, and an absent part is [`Cell::Nothing`].
pub(in crate::static_resolution) trait Row {
    fn cells(&self, cells: &mut Vec<Cell>);

    /// The file of each declaration the row names.
    fn files(&self, state: &mut dyn FnMut(&str)) {
        for cell in &written_out(self) {
            if let Cell::Declared(declared) = cell {
                state(&declared.path);
            }
        }
    }
}

impl Row for () {
    fn cells(&self, _cells: &mut Vec<Cell>) {}
}

/// The declaration `symbol` of the file at `path`, placed at `placement`.
pub(in crate::static_resolution) fn declared_cell(
    path: &str,
    placement: &DocumentPlacement,
    symbol: &SyntaxSymbol,
) -> Cell {
    Cell::Declared(Box::new(Declared {
        path: path.into(),
        module: placement.module().cloned(),
        identity: placement.logical_identity_for_symbol(symbol).cloned(),
        qualified_name: symbol.qualified_name.as_str().into(),
        ordinal: symbol.declaration_ordinal,
        name: symbol.name.as_str().into(),
        kind: symbol.kind,
        kinds: Kinds(symbol.kinds.as_slice().into()),
        container: symbol.container.as_deref().map(Into::into),
        visibility: symbol.visibility.as_deref().map(Into::into),
        has_name: symbol.name_range.is_some(),
        has_body: symbol.body_range.is_some(),
        structural: symbol.is_rust_structural_impl(),
    }))
}

impl Row for Target<'_> {
    fn cells(&self, cells: &mut Vec<Cell>) {
        let file = self.file;
        cells.push(declared_cell(
            file.path.as_str(),
            file.placement,
            self.symbol,
        ));
    }

    fn files(&self, state: &mut dyn FnMut(&str)) {
        state(self.file.path.as_str());
    }
}

impl Row for &str {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.push(Cell::text(self));
    }
}

impl Row for String {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.push(Cell::text(self));
    }
}

impl<R: Row> Row for Option<R> {
    fn cells(&self, cells: &mut Vec<Cell>) {
        match self {
            Some(row) => row.cells(cells),
            None => cells.push(Cell::Nothing),
        }
    }
}

impl<R: Row> Row for Vec<R> {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.push(Cell::Count(self.len()));
        for row in self {
            row.cells(cells);
        }
    }
}

impl<A: Row, B: Row> Row for (A, B) {
    fn cells(&self, cells: &mut Vec<Cell>) {
        self.0.cells(cells);
        self.1.cells(cells);
    }
}

pub(in crate::static_resolution) fn written_out(row: &(impl Row + ?Sized)) -> Box<[Cell]> {
    let mut cells = Vec::new();
    row.cells(&mut cells);
    cells.into_boxed_slice()
}

impl Key {
    pub(in crate::static_resolution) fn heap_bytes(&self) -> usize {
        match self {
            Self::Path(path) => path_bytes(path),
            Self::Pair(first, second) => first.capacity().saturating_add(second.capacity()),
            Self::Member(path, class, member) => path
                .len()
                .saturating_add(class.len())
                .saturating_add(member.len()),
            Self::Declaration(path, name, _)
            | Self::PlacedDeclaration(path, name, _, _)
            | Self::ContextDeclaration(path, name, _, _)
            | Self::Wrapper(path, name, _, _) => path.len().saturating_add(name.len()),
            Self::Name(path) | Self::File(path) => path.len(),
        }
    }
}

pub(super) fn path_bytes(path: &[String]) -> usize {
    path.iter()
        .fold(std::mem::size_of_val(path), |bytes, part| {
            bytes.saturating_add(part.capacity())
        })
}

/// The questions for table rows, by the address of the key the table holds and whether only
/// its presence was asked.
type RowQuestions = HashMap<(usize, bool), Arc<Question>>;

/// The questions one publication put to the tables, shared by its steps and with the
/// publication before it. The tables must not change while it is used: a stage that fills
/// them has its own.
#[derive(Debug, Default)]
pub(in crate::static_resolution) struct Interned {
    earlier: Askers,
    /// The questions for table rows.
    rows: [RwLock<RowQuestions>; SHARDS],
    /// The other questions.
    others: [RwLock<HashSet<Arc<Question>>>; SHARDS],
}

impl Interned {
    pub(in crate::static_resolution) fn beside(earlier: &Askers) -> Self {
        Self {
            earlier: earlier.clone(),
            ..Self::default()
        }
    }

    /// The allocation the earlier index holds for `question`, or a new one.
    fn sharing(&self, question: Question) -> Arc<Question> {
        match self.earlier.held(&question) {
            Some(held) => Arc::clone(held),
            None => Arc::new(question),
        }
    }

    fn row(&self, at: (usize, bool), ask: impl FnOnce() -> Question) -> Arc<Question> {
        let shard = &self.rows[(at.0 >> 4) % SHARDS];
        let held = shard
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&at)
            .map(Arc::clone);
        held.unwrap_or_else(|| {
            let question = self.sharing(ask());
            Arc::clone(
                shard
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .entry(at)
                    .or_insert(question),
            )
        })
    }

    fn other(&self, question: Question) -> Arc<Question> {
        // The length of the key spreads the questions over the locks.
        let shard = &self.others[question.bytes() % SHARDS];
        let question = self.sharing(question);
        let mut others = shard.write().unwrap_or_else(PoisonError::into_inner);
        if let Some(held) = others.get(&question) {
            return Arc::clone(held);
        }
        others.insert(Arc::clone(&question));
        question
    }
}

/// The distinct questions one step puts to the tables. Without `interned` it keeps none.
#[derive(Default)]
pub(super) struct Asking {
    interned: Option<Arc<Interned>>,
    /// Whether the step fills the tables. It then reads each file a row names.
    fills: bool,
    held: Vec<Arc<Question>>,
    /// Addresses of keys and tables.
    seen: HashSet<(usize, bool)>,
    missed_paths: BTreeMap<TableName, BTreeSet<Vec<String>>>,
    missed_keys: BTreeSet<(TableName, Key)>,
    packages: BTreeSet<PackageQuestion>,
    below: BTreeSet<(TableName, Vec<String>)>,
    /// Addresses of the paths and the symbols of modules.
    modules: HashSet<(usize, usize)>,
    /// The same of the declarations the step reads.
    declarations: HashSet<(usize, usize)>,
    /// Addresses of the paths of the Rust files in which the step looks names up.
    bindings: HashSet<usize>,
    /// The names the step asked of each Python file.
    names: BTreeMap<String, BTreeSet<Box<str>>>,
    /// What the step asked of ECMAScript modules.
    exports: BTreeSet<Question>,
    full: bool,
}

impl Asking {
    pub(super) fn of(interned: Option<&Arc<Interned>>) -> Self {
        Self {
            interned: interned.map(Arc::clone),
            ..Self::default()
        }
    }

    pub(super) fn filling(interned: &Arc<Interned>) -> Self {
        Self {
            fills: true,
            ..Self::of(Some(interned))
        }
    }

    /// An empty list for one piece of the step.
    pub(super) fn piece(&self) -> Self {
        Self {
            fills: self.fills,
            ..Self::of(self.interned.as_ref())
        }
    }

    /// Adds what the pieces of the step asked. `interned` gives every piece the same
    /// allocation for a question, by which one that several pieces ask is listed once.
    pub(super) fn join(&mut self, pieces: Vec<Self>) {
        let listed = self
            .held
            .iter()
            .map(|question| Arc::as_ptr(question).addr());
        let mut listed = listed.collect::<HashSet<_>>();
        for piece in pieces {
            self.seen.extend(piece.seen);
            for (table, paths) in piece.missed_paths {
                self.missed_paths.entry(table).or_default().extend(paths);
            }
            self.missed_keys.extend(piece.missed_keys);
            self.packages.extend(piece.packages);
            self.below.extend(piece.below);
            self.modules.extend(piece.modules);
            self.declarations.extend(piece.declarations);
            self.bindings.extend(piece.bindings);
            for (path, names) in piece.names {
                self.names.entry(path).or_default().extend(names);
            }
            self.exports.extend(piece.exports);
            self.full |= piece.full;
            for question in piece.held {
                if listed.insert(Arc::as_ptr(&question).addr()) {
                    self.push(question);
                }
            }
        }
    }

    /// The questions of the step; [`Question::Unlisted`] stands for more than
    /// [`QUESTIONS_MAX`].
    pub(super) fn finish(self) -> Vec<Arc<Question>> {
        if self.full {
            let groups = self.held.iter().filter_map(|question| question.group());
            let groups = groups.collect::<BTreeSet<_>>();
            let questions = groups.into_iter().map(Question::Unlisted);
            questions.map(Arc::new).collect()
        } else {
            self.held
        }
    }

    /// Whether the step fills the tables.
    pub(super) const fn fills(&self) -> bool {
        self.fills
    }

    /// Whether every question so far is in the list. A step without a list names the files
    /// it read instead of declarations and places in them.
    pub(super) const fn is_complete(&self) -> bool {
        self.interned.is_some() && !self.full
    }

    /// Lists that the step reads `symbol` of the file at `path`.
    pub(super) fn declaration(&mut self, path: &str, symbol: &SyntaxSymbol) {
        let at = (path.as_ptr().addr(), std::ptr::from_ref(symbol).addr());
        if self.is_complete() && self.declarations.insert(at) {
            let name = symbol.qualified_name.as_str().into();
            let ordinal = symbol.declaration_ordinal;
            self.ask(Question::Declaration(path.into(), name, ordinal));
        }
    }

    /// Lists that the step asks what the Python file at `path` states of `name`.
    pub(super) fn name(&mut self, path: &str, name: &str) {
        if !self.is_complete() {
            return;
        }
        if let Some(names) = self.names.get_mut(path) {
            if names.contains(name) {
                return;
            }
            names.insert(name.into());
        } else {
            let names = BTreeSet::from([name.into()]);
            self.names.insert(path.to_owned(), names);
        }
        self.ask(Question::Declaration(path.into(), name.into(), 0));
    }

    /// Lists what the step asks an ECMAScript module.
    pub(super) fn module(&mut self, question: Question) {
        if self.is_complete() && !self.exports.contains(&question) {
            self.exports.insert(question.clone());
            self.ask(question);
        }
    }

    /// Lists that the step looks up names written in the file at `path`.
    pub(super) fn bindings(&mut self, path: &str) {
        if self.is_complete() && self.bindings.insert(path.as_ptr().addr()) {
            self.ask(Question::Bindings(path.into()));
        }
    }

    fn push(&mut self, question: Arc<Question>) {
        if self.held.len() < QUESTIONS_MAX {
            self.held.push(question);
        } else {
            self.full = true;
        }
    }

    /// Whether this is the first question for the row or the table at this address.
    fn found(&mut self, at: (usize, bool), ask: impl FnOnce() -> Question) -> bool {
        let Some(interned) = &self.interned else {
            return false;
        };
        if !self.seen.insert(at) {
            return false;
        }
        // Beyond the list the caller still records the files of each row it sees first.
        if !self.full {
            let question = interned.row(at, ask);
            self.push(question);
        }
        true
    }

    fn ask(&mut self, question: Question) {
        if let Some(interned) = &self.interned {
            let question = interned.other(question);
            self.push(question);
        }
    }

    /// Something asked of the package manifests.
    pub(super) fn package(&mut self, question: PackageQuestion) {
        if !self.full && self.packages.insert(question.clone()) {
            self.ask(Question::Package(question));
        }
    }

    /// A key asked of a table that has no rows of its own.
    fn answered(&mut self, form: Form, key: Key) {
        if !self.full && self.missed_keys.insert((form.table, key.clone())) {
            self.ask(Question::Row(form, key));
        }
    }

    fn missed<Q: Asked + ?Sized>(&mut self, form: Form, key: &Q) {
        if self.full {
            return;
        }
        if let Some(path) = key.path() {
            let missed = self.missed_paths.entry(form.table).or_default();
            if missed.contains(path) {
                return;
            }
            missed.insert(path.to_vec());
        } else if !self.missed_keys.insert((form.table, key.key())) {
            return;
        }
        self.ask(Question::Row(form, key.key()));
    }
}

/// Records that the step reads the text, the facts or a position of a declaration in the
/// file at `path`.
///
/// The file joins the files the step read, so an edit of it runs the step again. A body
/// edit does not: the step reads the same of the file, and what it names there takes its
/// present place.
pub(in crate::static_resolution) fn record_declarations(path: &str) {
    record_file(path);
}

/// Records the bindings used by an implementation whose header is retained in a row.
pub(in crate::static_resolution) fn record_bindings(path: &str) {
    reads(|reads| {
        reads.part(path);
        if reads.parts.contains(path) {
            reads.asking.bindings(path);
        }
    });
}

/// Records that the step reads `target` and nothing else of its file: its text, its facts,
/// its place, whether the configuration admits it, and the headers of the items around it.
///
/// An edit of the file runs the step again when it touches the declaration
/// (`SyntaxFacts::declaration_edit`), and always when it is not known what it touches. A
/// step that also resolves the types written there records them with [`record_naming`]. One
/// that goes through the items of the file reads more: it takes the file from `Files::get` or
/// records it with [`record_declarations`].
pub(in crate::static_resolution) fn record_declaration(target: Target<'_>) {
    reads(|reads| reads.declaration(target));
}

/// Records that the step reads `target` as [`record_declaration`] does, and looks up what the
/// types written there and in the headers around it name.
///
/// The names are found among the `use` items and the other bindings of the file, so an edit
/// of these runs the step again as well (`DeclarationEdit::keeps_bindings`). What a name stands
/// for outside the file the step asks the tables.
pub(in crate::static_resolution) fn record_naming(target: Target<'_>) {
    reads(|reads| reads.naming(target));
}

/// Records that the step asks whether the configuration admits the module `symbol` of the
/// file at `path`. A step that fills the tables keeps the module in its rows, so it reads
/// the file.
pub(in crate::static_resolution) fn record_module(path: &str, symbol: &SyntaxSymbol) {
    reads(|reads| {
        if reads.asking.fills {
            reads.file(path);
        }
        let asking = &mut reads.asking;
        let at = (path.as_ptr().addr(), std::ptr::from_ref(symbol).addr());
        if !asking.full && asking.modules.insert(at) {
            let key = module_key(path, symbol);
            asking.ask(Question::Row(TableName::ModuleAdmission.into(), key));
        }
    });
}

/// The key of a module among the answers of [`TableName::ModuleAdmission`].
pub(in crate::static_resolution) fn module_key(path: &str, symbol: &SyntaxSymbol) -> Key {
    declaration_key(path, symbol).key()
}

/// Records a lookup in `table`, which finds its answers without rows of its own
/// ([`Answering`]).
pub(in crate::static_resolution) fn record_answer(table: TableName, key: impl FnOnce() -> Key) {
    reads(|reads| reads.asking.answered(table.into(), key()));
}

/// Records a lookup of the row at `key`. `held` is the address of the key the table holds
/// there, which does not change while the table is read. A step that fills the tables reads
/// each of the `files` the row names.
pub(in crate::static_resolution) fn record_row<Q: Asked + ?Sized>(
    form: Form,
    key: &Q,
    held: Option<usize>,
    files: impl FnOnce(&mut dyn FnMut(&str)),
) {
    reads(|reads| match held {
        Some(address) => {
            let first = reads
                .asking
                .found((address, false), || Question::Row(form, key.key()));
            if first && reads.asking.fills {
                files(&mut |path| reads.file(path));
            }
        }
        None => reads.asking.missed(form, key),
    });
}

/// Records a lookup that asks only whether the table has a row at `key`.
pub(in crate::static_resolution) fn record_presence<Q: Asked + ?Sized>(
    form: Form,
    key: &Q,
    held: Option<usize>,
) {
    reads(|reads| match held {
        Some(address) => {
            reads
                .asking
                .found((address, true), || Question::Present(form, key.key()));
        }
        None => reads.asking.missed(form, key),
    });
}

/// Records a lookup that asks whether any path of the table starts with `prefix`.
pub(in crate::static_resolution) fn record_below(form: Form, prefix: &[String]) {
    reads(|reads| {
        let asking = &mut reads.asking;
        if !asking.full && asking.below.insert((form.table, prefix.to_vec())) {
            asking.ask(Question::Below(form, prefix.to_vec()));
        }
    });
}

/// Rows by key. A step can reach them only through a lookup that is recorded.
#[derive(Debug)]
pub(in crate::static_resolution) struct Table<K, V> {
    name: TableName,
    rows: BTreeMap<K, V>,
}

impl<K: Ord, V> Table<K, V> {
    pub(in crate::static_resolution) const fn new(name: TableName) -> Self {
        Self {
            name,
            rows: BTreeMap::new(),
        }
    }

    pub(in crate::static_resolution) const fn form(&self) -> Form {
        Form {
            table: self.name,
            stage: Stage::FINISHED,
        }
    }

    pub(in crate::static_resolution) fn insert(&mut self, key: K, row: V) {
        self.rows.insert(key, row);
    }

    pub(in crate::static_resolution) fn entry(&mut self, key: K) -> btree_map::Entry<'_, K, V> {
        self.rows.entry(key)
    }

    pub(in crate::static_resolution) fn set_rows(&mut self, rows: BTreeMap<K, V>) {
        self.rows = rows;
    }

    /// The rows while the tables are prepared or measured, which no step does.
    pub(in crate::static_resolution) fn prepared_rows(&self) -> &BTreeMap<K, V> {
        debug_assert!(
            READS.with_borrow(|slot| slot.as_ref().is_none_or(|reads| reads.uncached)),
            "a recorded step reads a table through its lookups"
        );
        &self.rows
    }

    pub(in crate::static_resolution) fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
        Q: Asked + Ord + ?Sized,
        V: Row,
    {
        let found = self.rows.get_key_value(key);
        let held = found.map(|(held, _)| std::ptr::from_ref(held).addr());
        record_row(self.form(), key, held, |state| {
            if let Some((_, row)) = found {
                row.files(state);
            }
        });
        found.map(|(_, row)| row)
    }

    pub(in crate::static_resolution) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Asked + Ord + ?Sized,
    {
        let found = self.rows.get_key_value(key);
        let held = found.map(|(held, _)| std::ptr::from_ref(held).addr());
        record_presence(self.form(), key, held);
        found.is_some()
    }

    /// Every row, for a step that has to look through the table.
    pub(in crate::static_resolution) fn values(&self) -> btree_map::Values<'_, K, V>
    where
        V: Row,
    {
        reads(|reads| {
            let at = (std::ptr::from_ref(self).addr(), false);
            let first = reads.asking.found(at, || Question::Whole(self.form()));
            if first && reads.asking.fills {
                for row in self.rows.values() {
                    row.files(&mut |path| reads.file(path));
                }
            }
        });
        self.rows.values()
    }
}

/// A key as a table holds it.
pub(in crate::static_resolution) trait Held: Ord + Sized {
    /// The row at the owned form of a key.
    fn find<'row, V>(rows: &'row BTreeMap<Self, V>, key: &'row Key) -> Option<&'row V>;

    /// Whether any path starts with `prefix`. Keys that are no paths have none.
    fn below<V>(_rows: &BTreeMap<Self, V>, _prefix: &[String]) -> bool {
        false
    }
}

impl Held for Vec<String> {
    fn find<'row, V>(rows: &'row BTreeMap<Self, V>, key: &'row Key) -> Option<&'row V> {
        let Key::Path(path) = key else {
            return None;
        };
        rows.get(path)
    }

    fn below<V>(rows: &BTreeMap<Self, V>, prefix: &[String]) -> bool {
        rows.range::<[String], _>((Bound::Included(prefix), Bound::Unbounded))
            .next()
            .is_some_and(|(path, _)| path.starts_with(prefix))
    }
}

impl Held for (String, String) {
    fn find<'row, V>(rows: &'row BTreeMap<Self, V>, key: &'row Key) -> Option<&'row V> {
        let Key::Pair(first, second) = key else {
            return None;
        };
        rows.get(&(first.clone(), second.clone()))
    }
}

impl Held for String {
    fn find<'row, V>(rows: &'row BTreeMap<Self, V>, key: &'row Key) -> Option<&'row V> {
        let Key::Name(name) = key else {
            return None;
        };
        rows.get(&**name)
    }
}

impl Held for &str {
    fn find<'row, V>(rows: &'row BTreeMap<Self, V>, key: &'row Key) -> Option<&'row V> {
        let rows: &'row BTreeMap<&'row str, V> = rows;
        let Key::File(path) = key else {
            return None;
        };
        rows.get(&&**path)
    }
}

impl Held for DeclarationKey<'_> {
    fn find<'row, V>(rows: &'row BTreeMap<Self, V>, key: &'row Key) -> Option<&'row V> {
        let rows: &'row BTreeMap<DeclarationKey<'row>, V> = rows;
        let Key::Declaration(path, name, ordinal) = key else {
            return None;
        };
        rows.get(&(&**path, &**name, *ordinal))
    }
}

impl Held for (DeclarationKey<'_>, bool) {
    fn find<'row, V>(rows: &'row BTreeMap<Self, V>, key: &'row Key) -> Option<&'row V> {
        let rows: &'row BTreeMap<(DeclarationKey<'row>, bool), V> = rows;
        let Key::Wrapper(path, name, ordinal, mutable) = key else {
            return None;
        };
        rows.get(&((&**path, &**name, *ordinal), *mutable))
    }
}

/// A table that answers a recorded question again, without recording it.
pub(in crate::static_resolution) trait Answering {
    fn row_at<'row>(&'row self, key: &'row Key) -> Option<&'row dyn Row>;

    fn below(&self, prefix: &[String]) -> bool;

    /// Every row, in key order.
    fn every_row(&self) -> Vec<Cell>;
}

impl<K: Held, V: Row> Answering for Table<K, V> {
    fn row_at<'row>(&'row self, key: &'row Key) -> Option<&'row dyn Row> {
        K::find(&self.rows, key).map(|row| row as &dyn Row)
    }

    fn below(&self, prefix: &[String]) -> bool {
        K::below(&self.rows, prefix)
    }

    fn every_row(&self) -> Vec<Cell> {
        let mut cells = vec![Cell::Count(self.rows.len())];
        for row in self.rows.values() {
            row.cells(&mut cells);
        }
        cells
    }
}

#[cfg(test)]
mod tests {
    use super::super::askers::{Asker, Questions, Step};
    use super::super::{record, record_step, unobserved};
    use super::*;

    fn path(text: &str) -> Vec<String> {
        text.split("::").map(str::to_owned).collect()
    }

    fn bases(paths: &[&str]) -> Table<Vec<String>, ()> {
        let mut table = Table::new(TableName::Bases);
        for text in paths {
            table.insert(path(text), ());
        }
        table
    }

    #[test]
    fn a_pass_lists_each_question_once_with_its_misses() {
        let table = bases(&["app::a"]);
        let form = table.form();
        let interned = Arc::new(Interned::default());
        let ((), reads) = record("src/lib.rs", Some(&interned), || {
            for _ in 0..2 {
                assert!(table.get(&path("app::a")).is_some());
                assert!(table.contains_key(&path("app::a")));
                assert!(!table.contains_key(&path("app::b")));
                record_below(table.form(), &path("app"));
                assert_eq!(table.values().count(), 1);
                record_declarations("src/lib.rs");
                record_declarations("src/a.rs");
            }
            assert!(!unobserved(|| table.contains_key(&path("app::c"))));
        });
        assert_eq!(reads.files.iter().collect::<Vec<_>>(), ["src/a.rs"]);
        assert_eq!(
            reads.asking.finish(),
            [
                Question::Row(form, Key::Path(path("app::a"))),
                Question::Present(form, Key::Path(path("app::a"))),
                Question::Row(form, Key::Path(path("app::b"))),
                Question::Below(form, path("app")),
                Question::Whole(form),
            ]
            .map(Arc::new)
        );
    }

    #[test]
    fn steps_share_a_question_with_each_other_and_with_the_earlier_index() {
        let table = bases(&["app::a"]);
        let ask = |interned: &Arc<Interned>| {
            let ((), questions) = record_step("src/lib.rs", interned, || {
                table.get(&path("app::a"));
                table.get(&path("app::b"));
            });
            questions.expect("a listed step")
        };
        let same = |first: &Questions, second: &Questions| {
            let (first, second) = (first.as_slice(), second.as_slice());
            first.len() == second.len()
                && first
                    .iter()
                    .zip(second)
                    .all(|(first, second)| Arc::ptr_eq(first, second))
        };
        let interned = Arc::new(Interned::default());
        let first = ask(&interned);
        assert!(same(&first, &ask(&interned)));
        let mut askers = Askers::default();
        let asker = Asker {
            path: rift_core::ProjectPath::new("src/lib.rs").expect("a path"),
            step: Step::Table(Stage(0)),
        };
        askers.register(&asker, first.clone());
        assert!(same(&first, &ask(&Arc::new(Interned::beside(&askers)))));
        assert!(!same(&first, &ask(&Arc::new(Interned::default()))));
    }

    #[test]
    fn a_table_answers_a_question_again_without_a_record() {
        let mut table = Table::new(TableName::Values);
        table.insert(path("app::a"), "first");
        let interned = Arc::new(Interned::default());
        let ((), reads) = record("src/lib.rs", Some(&interned), || {
            let table: &dyn Answering = &table;
            let row = |text| table.row_at(&Key::Path(path(text))).map(written_out);
            assert_eq!(row("app::a"), Some(Box::from([Cell::text("first")])));
            assert_eq!(row("app::b"), None);
            assert!(table.row_at(&Key::File("app::a".into())).is_none());
            assert_eq!(
                (table.below(&path("app")), table.below(&path("b"))),
                (true, false)
            );
            assert_eq!(table.every_row(), [Cell::Count(1), Cell::text("first")]);
        });
        assert!(reads.asking.finish().is_empty());
    }

    struct DeclaredIn(&'static str);

    impl Row for DeclaredIn {
        fn cells(&self, cells: &mut Vec<Cell>) {
            cells.push(Cell::Declared(Box::new(Declared {
                path: self.0.into(),
                module: None,
                identity: None,
                qualified_name: "Item".into(),
                ordinal: 0,
                name: "Item".into(),
                kind: "struct",
                kinds: Kinds(Box::default()),
                container: None,
                visibility: None,
                has_name: true,
                has_body: true,
                structural: false,
            })));
        }
    }

    #[test]
    fn a_step_that_fills_the_tables_reads_the_files_its_rows_name() {
        let mut table = Table::new(TableName::Types);
        table.insert(path("app::a"), DeclaredIn("src/a.rs"));
        table.insert(path("app::b"), DeclaredIn("src/lib.rs"));
        let interned = Arc::new(Interned::default());
        let read = || {
            assert!(table.get(&path("app::a")).is_some());
            assert!(table.get(&path("app::b")).is_some());
        };
        let ((), questions) = record_step("src/lib.rs", &interned, read);
        let files = questions
            .expect("a listed step")
            .as_slice()
            .iter()
            .filter_map(|question| match question.as_ref() {
                Question::File(path) => Some(path.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(files, ["src/a.rs"]);
        let ((), reads) = record("src/lib.rs", Some(&interned), read);
        assert!(reads.files.is_empty());
    }

    /// A row that is read after the list is full names its file all the same: an edit that
    /// moves the declaration there changes no row.
    #[test]
    fn a_step_with_too_many_questions_reads_the_files_its_rows_name() {
        let last = path("app::zz_last");
        let mut table = Table::new(TableName::Types);
        for number in 0..=QUESTIONS_MAX {
            table.insert(path(&format!("app::a{number}")), DeclaredIn("src/lib.rs"));
        }
        table.insert(last.clone(), DeclaredIn("src/last.rs"));
        let interned = Arc::new(Interned::default());
        let ((), questions) = record_step("src/lib.rs", &interned, || {
            for number in 0..=QUESTIONS_MAX {
                assert!(table.get(&path(&format!("app::a{number}"))).is_some());
            }
            assert!(table.get(&last).is_some());
        });
        assert_eq!(
            questions.expect("few files").as_slice(),
            [
                Question::File("src/last.rs".into()),
                Question::Unlisted(TableGroup::Rust)
            ]
            .map(Arc::new)
        );
    }
}
