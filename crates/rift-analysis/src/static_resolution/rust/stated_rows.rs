//! The rows each Rust file states about the namespaces by itself.
//!
//! They follow from the syntax of the file, its placement, its configuration, the macros
//! the graph admits in it and its crate keys, and from no other file. So one publication
//! hands them to the next, and only the files that differ in one of these state theirs
//! again. A row names a declaration by its file and its place there, and is bound to the
//! sources of a publication when it is read.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};

use get_size2::GetSizeTracker;
use rift_core::ProjectPath;
use rift_protocol::read::SymbolKind;
use rift_protocol::retained_arc_material;
use rift_syntax::{
    ByteRange, DocumentPlacement, RustKeyword, RustSymbolKind, SyntaxFacts, SyntaxSymbol,
};

use super::sorted_map::SortedMap;
use super::{
    File, Namespaces, StaticSource, Target, inherent_member, path_cells, structural_owner,
};
use crate::static_resolution::replay::askers::{Form, Stage};
use crate::static_resolution::replay::changed_rows::ChangedRows;
use crate::static_resolution::replay::lookups::{
    Asked, Cell, Key, TableName, declared_cell, module_key, record_below, record_presence,
    record_row,
};

/// The stage that leaves a table with what the files state. Later stages add to it.
pub(super) const STATED: Stage = Stage(2);

/// Every table with stated rows.
const TABLES: [TableName; 13] = [
    TableName::Guarded,
    TableName::Bases,
    TableName::ConditionalModules,
    TableName::ConstantsAndStatics,
    TableName::ExportedMacros,
    TableName::Fields,
    TableName::InactiveModules,
    TableName::Members,
    TableName::Methods,
    TableName::Modules,
    TableName::StructuralTypes,
    TableName::Types,
    TableName::Values,
];

/// The forms whose differing rows every list of [`StatedRows::changed_since`] names, so no
/// answer has to be held for them.
pub(in crate::static_resolution) fn always_listed() -> BTreeSet<Form> {
    let stated = TABLES.into_iter().map(stated_form);
    let others = [
        TableName::Files,
        TableName::CrateContexts,
        TableName::ModuleAdmission,
    ];
    others.into_iter().map(Form::from).chain(stated).collect()
}

/// The form in which the files state the rows of a table.
pub(super) fn stated_form(table: TableName) -> Form {
    match table {
        TableName::Types | TableName::Values | TableName::Members | TableName::Methods => Form {
            table,
            stage: STATED,
        },
        _ => table.into(),
    }
}

/// Separates the segments of a [`PathKey`]. No name and no path contains it.
const SEPARATOR: char = '\0';

/// The segments of a declaration path in one text. The separator sorts before every other
/// character, so keys sort as the lists of their segments do.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct PathKey(Arc<str>);

impl PathKey {
    pub(super) fn new<S: AsRef<str>>(path: &[S]) -> Self {
        Self(Self::text(path).into())
    }

    fn text<S: AsRef<str>>(path: &[S]) -> String {
        let bytes = path.iter().map(|part| part.as_ref().len()).sum::<usize>();
        let mut text = String::with_capacity(bytes + path.len().saturating_sub(1));
        for (at, part) in path.iter().enumerate() {
            if at > 0 {
                text.push(SEPARATOR);
            }
            text.push_str(part.as_ref());
        }
        text
    }

    fn parts(&self) -> impl Iterator<Item = &str> {
        self.0.split(SEPARATOR)
    }

    pub(super) fn to_path(&self) -> Vec<String> {
        self.parts().map(str::to_owned).collect()
    }

    /// Encode the query on the first comparison. An empty table needs no
    /// encoding, and all comparisons in a binary search share the same text.
    pub(super) fn order<S: AsRef<str>>(path: &[S]) -> impl Fn(&Self) -> Ordering {
        let text = std::cell::OnceCell::new();
        move |key| {
            if path.is_empty() {
                Ordering::Greater
            } else {
                key.0.as_ref().cmp(text.get_or_init(|| Self::text(path)))
            }
        }
    }

    /// The last segment.
    pub(super) fn name(&self) -> &str {
        self.0.rsplit(SEPARATOR).next().unwrap_or_default()
    }

    /// The path of the member `name` of the type at this path.
    pub(super) fn member(&self, name: &str) -> Self {
        Self(format!("{}{SEPARATOR}{name}", self.0).into())
    }

    /// Whether this is the path of the member `name` of the type at `owner`.
    pub(super) fn is_member(&self, owner: &Self, name: &str) -> bool {
        let rest = self.0.strip_prefix(&*owner.0);
        rest.and_then(|rest| rest.strip_prefix(SEPARATOR)) == Some(name)
    }

    pub(super) fn starts_with(&self, prefix: &[String]) -> bool {
        let mut parts = self.parts();
        prefix
            .iter()
            .all(|part| parts.next() == Some(part.as_str()))
    }

    /// The bytes of the text.
    pub(super) fn bytes(&self) -> usize {
        self.0.len()
    }
}

/// The module of a file in one of the crates that compile it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct FileModulePaths {
    pub(super) base: Vec<String>,
    pub(super) test_base: Vec<String>,
    /// The modules the file declares with a body, in source order.
    pub(super) inline: Vec<InlineModule>,
    /// Where an inline module takes over or resumes after a nested body.
    starts: Box<[(u64, usize)]>,
}

impl FileModulePaths {
    pub(super) fn new(base: Vec<String>, inline: Vec<InlineModule>) -> Self {
        let mut events = Vec::new();
        for (ordinal, module) in inline.iter().enumerate() {
            if module.path.len() > base.len() && module.body.start < module.body.end {
                events.push((module.body.start, true, ordinal));
                events.push((module.body.end, false, ordinal));
            }
        }
        events.sort_unstable();
        // Prefer the longest path and, on ties, the first declaration. The
        // width of a body alone does not determine the depth of its path.
        let mut open = BTreeSet::new();
        let mut starts = Vec::new();
        for boundary in events.chunk_by(|a, b| a.0 == b.0) {
            for &(_, entering, ordinal) in boundary {
                let key = (std::cmp::Reverse(inline[ordinal].path.len()), ordinal);
                if entering {
                    open.insert(key);
                } else {
                    open.remove(&key);
                }
            }
            if let Some(&(_, ordinal)) = open.first() {
                starts.push((boundary[0].0, ordinal));
            }
        }
        let mut test_base = base.clone();
        super::test_build::in_test(&mut test_base);
        Self {
            base,
            test_base,
            inline,
            starts: starts.into_boxed_slice(),
        }
    }

    pub(super) fn enclosing(&self, position: u64, work: &mut super::Work) -> Option<&InlineModule> {
        let end = self.starts.partition_point(|&(start, _)| {
            work.charge();
            start <= position
        });
        let &(_, ordinal) = self.starts[..end].last()?;
        let module = &self.inline[ordinal];
        // Between sibling bodies the last module has already ended.
        work.charge();
        module.body.contains(position).then_some(module)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct InlineModule {
    pub(super) test_path: Vec<String>,
    pub(super) path: Vec<String>,
    pub(super) body: ByteRange,
}

impl InlineModule {
    pub(super) fn new(path: Vec<String>, body: ByteRange) -> Self {
        let mut test_path = path.clone();
        super::test_build::in_test(&mut test_path);
        Self {
            test_path,
            path,
            body,
        }
    }
}

/// One declaration that states a key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Contributor {
    pub(super) path: ProjectPath,
    /// The place of the declaration among the symbols of the file.
    ordinal: u32,
    /// For a method, the place of its implementation among those of the file; for a type
    /// without a name of its own, the place of its row among those of the file; for a
    /// module item or a field, the placement that states it ([`other_placement`]); else zero.
    place: u32,
}

impl Contributor {
    /// The declaration at `ordinal` in the file, at the own placement of the file.
    pub(super) const fn declared(path: ProjectPath, ordinal: u32) -> Self {
        Self {
            path,
            ordinal,
            place: 0,
        }
    }

    /// The place of the declaration among the symbols of the file.
    pub(super) const fn ordinal(&self) -> usize {
        self.ordinal as usize
    }

    /// For a method, the place of its implementation among those of the file.
    pub(super) const fn implementation(&self) -> usize {
        self.place as usize
    }

    /// A projected associated type already has the path of its implementation.
    pub(super) fn member_placement(&self) -> Option<usize> {
        other_placement(TableName::Members, self.place)
    }

    /// For a field, the other placement of its file that states it; `None` for the own one.
    pub(super) fn field_placement(&self) -> Option<usize> {
        other_placement(TableName::Fields, self.place)
    }
}

/// The placement of the file, by its position among the other ones, that states the row
/// of a module item, associated type or field; `None` for its own placement and for every other row.
fn other_placement(table: TableName, place: u32) -> Option<usize> {
    let of_items = matches!(
        table,
        TableName::Bases
            | TableName::Guarded
            | TableName::ConstantsAndStatics
            | TableName::Fields
            | TableName::Members
            | TableName::Modules
            | TableName::Types
            | TableName::Values
    );
    (place as usize).checked_sub(1).filter(|_| of_items)
}

/// Every declaration that states one key, by file and place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Contributors {
    One(Contributor),
    Many {
        by: Arc<[Contributor]>,
        /// Whether all are implementations of one type at one path, so that the first
        /// stands for them.
        one_path: bool,
    },
}

impl Contributors {
    fn of(mut contributors: Vec<Contributor>, one_path: bool) -> Option<Self> {
        match contributors.len() {
            0 => None,
            1 => contributors.pop().map(Self::One),
            _ => Some(Self::Many {
                by: contributors.into(),
                one_path,
            }),
        }
    }

    pub(super) fn as_slice(&self) -> &[Contributor] {
        match self {
            Self::One(contributor) => std::slice::from_ref(contributor),
            Self::Many { by, .. } => by,
        }
    }

    /// The one declaration the row names; `None` when several claim its key.
    pub(super) fn named(&self) -> Option<&Contributor> {
        match self {
            Self::One(contributor) => Some(contributor),
            Self::Many { by, one_path } => by.first().filter(|_| *one_path),
        }
    }
}

type Rows = SortedMap<PathKey, Contributors>;

#[derive(Debug, PartialEq, Eq)]
struct Statement {
    table: TableName,
    key: PathKey,
    ordinal: u32,
    place: u32,
}

/// An implementation of a type without a name of its own. Several of one type share a row
/// as long as they lie at one path.
#[derive(Debug, PartialEq, Eq)]
struct Structural {
    /// The path in the crate the row belongs to.
    path: PathKey,
    /// The path under the own crate key of the file.
    keyed: PathKey,
}

/// What one file states.
#[derive(Debug)]
pub(super) struct FileRows {
    selected: bool,
    own: FileModulePaths,
    /// Its module paths in each other crate that declares it, in the order of its crate
    /// keys after the first.
    others: Vec<FileModulePaths>,
    /// The items whose condition the configuration leaves open, by their ranges.
    unavailable: Box<[ByteRange]>,
    statements: Box<[Statement]>,
    structural: Box<[Structural]>,
    /// One step for each declaration, and one for each structural row, whose path is
    /// compared when the contributors of its key change.
    used: usize,
    /// The facts and the placement the rows were read from, while the index holds them.
    facts: Weak<SyntaxFacts>,
    placement: Option<Arc<DocumentPlacement>>,
}

impl PartialEq for FileRows {
    /// Equal rows, whichever allocation they were read from.
    fn eq(&self, other: &Self) -> bool {
        self.selected == other.selected
            && self.own == other.own
            && self.others == other.others
            && self.unavailable == other.unavailable
            && self.statements == other.statements
            && self.structural == other.structural
            && self.used == other.used
    }
}

#[derive(Clone, Copy, Debug)]
enum Item {
    Member,
    Value,
    Constant,
    Type,
    Method { place: u32, object: bool },
}

#[derive(Clone, Copy, Debug)]
enum Action {
    InactiveModule,
    Structural,
    Module,
    Item(Item),
    Unavailable,
}

#[derive(Clone, Copy, Debug)]
struct Emission {
    action: Action,
    conditional: bool,
}

/// What a file that several crates compile states about its module items and the fields of
/// its types at its other placements. It states these also when no crate selects it as a
/// module file.
#[derive(Debug)]
struct PlacedRows {
    statements: Box<[Statement]>,
    used: usize,
    /// The facts and the placements the rows were read from.
    facts: Weak<SyntaxFacts>,
    placements: Box<[Arc<DocumentPlacement>]>,
}

impl PartialEq for PlacedRows {
    fn eq(&self, other: &Self) -> bool {
        self.statements == other.statements && self.used == other.used
    }
}

impl PlacedRows {
    /// The rows of the file `physical` at each placement of `placed`.
    fn of<'source>(
        physical: &File<'source>,
        placed: &[&'source StaticSource<'source>],
        selection: &super::ModuleSelection,
        admitted: &impl Fn(Target<'source>) -> bool,
        configurations: &super::RustConfigurations<'_>,
    ) -> Option<Self> {
        let first = placed.first()?;
        let mut statements = Vec::new();
        let mut used = 0;
        for (place, &file) in (1_u32..).zip(placed) {
            let mut state = |table, path: &[String], ordinal| {
                statements.push(Statement {
                    table,
                    key: PathKey::new(path),
                    ordinal,
                    place,
                });
            };
            let base = file.placement.module_path();
            let key = selection.projected_key(file.path, base);
            let test = key.as_deref().is_some_and(super::test_build::is_test);
            let config = configurations.for_file(file.path.as_str(), file.placement.rust_package());
            let conditions = super::Admissions::new(&physical.read_conditions(Some(&config)));
            used += physical.facts.conditional_items().len();
            if !base.is_empty() {
                let mut placed = base.to_vec();
                apply_key(&mut placed, key.as_ref());
                state(TableName::Bases, &placed, 0);
            }
            for (ordinal, symbol) in (0_u32..).zip(file.facts.symbols()) {
                used += 1;
                let tables = Self::tables(physical, symbol);
                let admission = conditions.at(symbol.item_range.start).selected;
                if tables.is_empty() {
                    continue;
                }
                let target = Target { file, symbol };
                if let Some(mut path) = target.admitted_path().filter(|_| admitted(target)) {
                    apply_key(&mut path, key.as_ref());
                    if admission.admitted() != Some(true) || (test && admission.test != Some(true))
                    {
                        state(TableName::Guarded, &path, ordinal);
                        continue;
                    }
                    if admission.test_only() && !test {
                        if tables.contains(&TableName::Modules) {
                            state(TableName::InactiveModules, &path, ordinal);
                        }
                        super::test_build::in_test(&mut path);
                    }
                    for table in tables {
                        state(*table, &path, ordinal);
                    }
                }
            }
        }
        let shares_facts =
            |facts: &&Arc<SyntaxFacts>| std::ptr::eq(Arc::as_ptr(facts), first.facts);
        Some(Self {
            statements: statements.into(),
            used,
            facts: physical
                .document
                .replay_facts
                .filter(shares_facts)
                .map(Arc::downgrade)
                .unwrap_or_default(),
            placements: placed
                .iter()
                .map(|file| Arc::new(file.placement.clone()))
                .collect(),
        })
    }

    /// The tables with a row for a declaration of `file` at another placement.
    fn tables(file: &File<'_>, symbol: &SyntaxSymbol) -> &'static [TableName] {
        match symbol.kind {
            kind if RustSymbolKind::Field.matches(kind) => &[TableName::Fields],
            kind if RustSymbolKind::Variant.matches(kind) => &[TableName::Values],
            kind if RustSymbolKind::TypeAlias.matches(kind)
                && inherent_member(file, symbol).is_some() =>
            {
                &[TableName::Members]
            }
            _ if symbol.is_rust_module_source() || !file.is_module_item(symbol) => &[],
            kind if RustSymbolKind::Constant.matches(kind)
                || RustSymbolKind::Static.matches(kind) =>
            {
                &[TableName::ConstantsAndStatics]
            }
            kind if RustSymbolKind::Module.matches(kind) => &[TableName::Types, TableName::Modules],
            _ if symbol.kinds.contains(&SymbolKind::Type) => &[TableName::Types],
            kind if RustSymbolKind::Function.matches(kind) => &[TableName::Values],
            _ => &[],
        }
    }

    fn bytes(&self, path: &ProjectPath) -> usize {
        let placements = self.placements.iter().map(|placement| {
            let (heap, _) = placement.retained_heap(get_size2::StandardTracker::new());
            heap.saturating_add(size_of::<DocumentPlacement>())
        });
        placements
            .fold(stated_bytes(&self.statements), usize::saturating_add)
            .saturating_add(path.as_str().len())
            .saturating_add(size_of::<Self>())
    }
}

/// What one file states, for the tables: at its own placement and at the others.
#[derive(Default)]
pub(super) struct Restated {
    own: Option<FileRows>,
    placed: Option<PlacedRows>,
}

impl Restated {
    /// Only the guarded rows of an unselected module file can be read, by
    /// sites that also require the module's predicates.
    pub(super) fn of<'source>(
        file: &File<'source>,
        placed: &[&'source StaticSource<'source>],
        (keys, selected): (Option<&[String]>, bool),
        selection: &super::ModuleSelection,
        admitted: &impl Fn(Target<'source>) -> bool,
        configurations: &super::RustConfigurations<'_>,
    ) -> Self {
        Self {
            own: Some(FileRows::of(file, keys, selected, admitted)),
            placed: PlacedRows::of(file, placed, selection, admitted, configurations),
        }
    }
}

/// Each statement as an edit of the tables that adds it or takes it out.
fn edits<'rows>(
    statements: &'rows [Statement],
    path: &'rows ProjectPath,
    added: bool,
) -> impl Iterator<Item = Edit<'rows>> {
    statements.iter().map(move |row| Edit {
        table: row.table,
        key: &row.key,
        by: Contributor {
            path: path.clone(),
            ordinal: row.ordinal,
            place: row.place,
        },
        added,
    })
}

/// The bytes the statements take, with their places in the tables.
fn stated_bytes(statements: &[Statement]) -> usize {
    let place = size_of::<Statement>()
        .saturating_add(size_of::<(PathKey, Contributors)>())
        .saturating_add(2 * size_of::<usize>());
    let rows = statements.iter().map(|row| row.key.0.len() + place);
    rows.fold(0, usize::saturating_add)
}

/// Keep the declared crate name unless the placement has its own key for that crate.
pub(super) fn apply_key(path: &mut [String], key: Option<&String>) {
    if let (Some(key), Some(name)) = (key, path.first_mut())
        && key
            .strip_prefix(name.as_str())
            .is_some_and(|rest| rest.starts_with('@'))
    {
        name.clone_from(key);
    }
}

/// `path` in the crate with the key `key`.
fn with_crate(path: &[String], key: &str) -> Vec<String> {
    let mut path = path.to_vec();
    if let Some(first) = path.first_mut() {
        key.clone_into(first);
    }
    path
}

impl FileRows {
    /// The rows of `file`, whose crate keys are `keys`.
    pub(super) fn of<'source>(
        file: &File<'source>,
        keys: Option<&[String]>,
        selected: bool,
        admitted: &impl Fn(Target<'source>) -> bool,
    ) -> Self {
        let document = file.document;
        let (own_key, other_keys) = keys
            .and_then(<[String]>::split_first)
            .map_or((None, &[][..]), |(own, others)| (Some(own), others));
        let written = document.placement.module_path();
        let modules = |key: Option<&String>| ModuleDeclarations {
            base: key.map_or_else(|| written.to_vec(), |key| with_crate(written, key)),
            inline: Vec::new(),
        };
        let mut stating = Stating {
            own_key,
            own: modules(own_key),
            others: other_keys.iter().map(|key| modules(Some(key))).collect(),
            unavailable: Vec::new(),
            statements: Vec::new(),
            structural: Vec::new(),
        };
        let mut used = 0;
        for (ordinal, symbol) in (0_u32..).zip(document.facts.symbols()) {
            if symbol.is_rust_local_binding() || symbol.is_rust_library_root() {
                continue;
            }
            used += 1;
            let target = Target {
                file: document,
                symbol,
            };
            if symbol.is_rust_macro_method() && !admitted(target) {
                continue;
            }
            let Some(path) = target.admitted_path() else {
                continue;
            };
            let admission = file.admission_at(symbol.item_range.start);
            let active = admission.admitted();
            if (!selected || active != Some(true)) && !file.skip_site(symbol.item_range) {
                stating.guarded(symbol, ordinal, &path, !selected || active == Some(false));
            }
            if selected && let Some(emission) = Self::select(file, target, active) {
                if own_key.is_some_and(|key| super::test_build::is_test(key))
                    && admission.test != Some(true)
                {
                    continue;
                }
                let test_only = admission.test_only();
                if test_only
                    && matches!(emission.action, Action::Module)
                    && !own_key.is_some_and(|key| super::test_build::is_test(key))
                {
                    stating.state(
                        symbol,
                        ordinal,
                        &path,
                        Emission {
                            action: Action::InactiveModule,
                            conditional: false,
                        },
                        false,
                    );
                }
                stating.state(symbol, ordinal, &path, emission, test_only);
            }
        }
        if selected {
            stating.state_bases();
        }
        used += stating.structural.len();
        stating.unavailable.sort_unstable();
        stating.unavailable.dedup();
        Self {
            selected,
            own: stating.own.finish(),
            others: stating
                .others
                .into_iter()
                .map(ModuleDeclarations::finish)
                .collect(),
            unavailable: stating.unavailable.into(),
            statements: stating.statements.into(),
            structural: stating.structural.into(),
            used,
            facts: document
                .replay_facts
                .filter(|facts| std::ptr::eq(Arc::as_ptr(facts), document.facts))
                .map(Arc::downgrade)
                .unwrap_or_default(),
            placement: document
                .replay_placement
                .filter(|placement| std::ptr::eq(Arc::as_ptr(placement), document.placement))
                .cloned(),
        }
    }

    fn select<'source>(
        file: &File<'source>,
        target: Target<'source>,
        active: Option<bool>,
    ) -> Option<Emission> {
        let symbol = target.symbol;
        if active == Some(false) {
            return RustSymbolKind::Module
                .matches(symbol.kind)
                .then_some(Emission {
                    action: Action::InactiveModule,
                    conditional: false,
                });
        }
        let conditional = active != Some(true);
        let action = match symbol.kind {
            text if RustSymbolKind::Impl.matches(text) && structural_owner(target) => {
                Action::Structural
            }
            text if RustSymbolKind::Impl.matches(text) && conditional => Action::Unavailable,
            text if RustSymbolKind::Impl.matches(text) => return None,
            text if RustSymbolKind::Module.matches(text) => Action::Module,
            _ => {
                let item = if (RustSymbolKind::Constant.matches(symbol.kind)
                    || RustSymbolKind::Static.matches(symbol.kind))
                    && file.is_module_item(symbol)
                {
                    Item::Constant
                } else if RustSymbolKind::Variant.matches(symbol.kind) {
                    Item::Value
                } else if symbol.kinds.contains(&SymbolKind::Type) && file.is_module_item(symbol) {
                    Item::Type
                } else if symbol.kinds.contains(&SymbolKind::Callable) {
                    if let Some(implementation) = inherent_member(file, symbol) {
                        let place = file
                            .facts
                            .inherent_impls()
                            .element_offset(implementation)
                            .expect("member of source implementations");
                        Item::Method {
                            place: u32::try_from(place).expect("fewer items than source bytes"),
                            object: file
                                .text(implementation.type_path)
                                .is_some_and(super::trait_objects::is_object_type),
                        }
                    } else if file.is_module_item(symbol) {
                        Item::Value
                    } else {
                        Item::Member
                    }
                } else {
                    Item::Member
                };
                if matches!(item, Item::Member)
                    && !conditional
                    && symbol.container.is_none()
                    && !exported_macro(symbol)
                {
                    return None;
                }
                Action::Item(item)
            }
        };
        Some(Emission {
            action,
            conditional,
        })
    }

    /// The bytes the rows take, with their places in the tables.
    fn bytes(&self, path: &ProjectPath) -> usize {
        stated_bytes(&self.statements)
            .saturating_add(self.heap_bytes())
            .saturating_add(path.as_str().len())
            .saturating_add(size_of::<Self>())
    }

    /// The bytes behind the rows, without the statements.
    fn heap_bytes(&self) -> usize {
        let segments = |path: &[String]| {
            path.iter().fold(size_of_val(path), |bytes, part| {
                bytes.saturating_add(part.len())
            })
        };
        let modules = std::iter::once(&self.own)
            .chain(&self.others)
            .map(|paths| {
                let inline = paths.inline.iter().map(|inline| {
                    size_of::<InlineModule>()
                        .saturating_add(segments(&inline.path))
                        .saturating_add(segments(&inline.test_path))
                });
                inline
                    .fold(
                        segments(&paths.base).saturating_add(segments(&paths.test_base)),
                        usize::saturating_add,
                    )
                    .saturating_add(size_of_val(paths.starts.as_ref()))
                    .saturating_add(size_of::<FileModulePaths>())
            })
            .fold(0, usize::saturating_add);
        let structural = self.structural.iter().map(|row| {
            size_of::<Structural>()
                .saturating_add(row.path.0.len())
                .saturating_add(row.keyed.0.len())
        });
        structural
            .fold(modules, usize::saturating_add)
            .saturating_add(size_of_val(self.unavailable.as_ref()))
    }
}

/// Whether other modules reach the macro by its name alone.
fn exported_macro(symbol: &SyntaxSymbol) -> bool {
    RustSymbolKind::Macro.matches(symbol.kind)
        && symbol.visibility.as_deref() == Some(RustKeyword::Pub.as_str())
}

/// One placement while the file is still adding modules.
struct ModuleDeclarations {
    base: Vec<String>,
    inline: Vec<InlineModule>,
}

impl ModuleDeclarations {
    fn finish(self) -> FileModulePaths {
        FileModulePaths::new(self.base, self.inline)
    }
}

/// The rows of one file while they are read.
struct Stating<'keys> {
    own_key: Option<&'keys String>,
    own: ModuleDeclarations,
    others: Vec<ModuleDeclarations>,
    unavailable: Vec<ByteRange>,
    statements: Vec<Statement>,
    structural: Vec<Structural>,
}

impl Stating<'_> {
    /// Keep a physical definition for a site under the same guard, without
    /// installing it as an ordinary name, export or method.
    fn guarded(&mut self, symbol: &SyntaxSymbol, ordinal: u32, path: &[String], add_scope: bool) {
        if RustSymbolKind::Impl.matches(symbol.kind) {
            return;
        }
        let mut path = path.to_vec();
        apply_key(&mut path, self.own_key);
        self.statements.push(Statement {
            table: TableName::Guarded,
            key: PathKey::new(&path),
            ordinal,
            place: 0,
        });
        if add_scope
            && RustSymbolKind::Module.matches(symbol.kind)
            && let Some(body) = symbol.body_range
        {
            self.own.inline.push(InlineModule::new(path, body));
        }
    }

    /// States the declaration at `path` under each crate key of its file: in the module
    /// paths of each other crate that declares the file, then under the own key.
    fn state(
        &mut self,
        symbol: &SyntaxSymbol,
        ordinal: u32,
        path: &[String],
        emission: Emission,
        test_only: bool,
    ) {
        if emission.conditional {
            self.unavailable.push(symbol.item_range);
        }
        let mut own = path.to_vec();
        apply_key(&mut own, self.own_key);
        if test_only {
            super::test_build::in_test(&mut own);
        }
        let keyed = PathKey::new(&own);
        for other in 0..self.others.len() {
            let Some(key) = self.others[other].base.first() else {
                continue;
            };
            let mut path = with_crate(path, key);
            if test_only {
                super::test_build::in_test(&mut path);
            }
            if let Some(inline) = self.state_at(symbol, ordinal, path, &keyed, emission) {
                self.others[other].inline.push(inline);
            }
        }
        let mut path = match (self.own_key, self.own.base.is_empty()) {
            (Some(key), false) => with_crate(path, key),
            _ => path.to_vec(),
        };
        if test_only {
            super::test_build::in_test(&mut path);
        }
        if let Some(inline) = self.state_at(symbol, ordinal, path, &keyed, emission) {
            self.own.inline.push(inline);
        }
    }

    /// States a declaration at `path`, and returns the module it opens there.
    fn state_at(
        &mut self,
        symbol: &SyntaxSymbol,
        ordinal: u32,
        path: Vec<String>,
        keyed: &PathKey,
        emission: Emission,
    ) -> Option<InlineModule> {
        let mut state = |table, key: &PathKey, place| {
            self.statements.push(Statement {
                table,
                key: key.clone(),
                ordinal,
                place,
            });
        };
        let key = PathKey::new(&path);
        let crate_name = path.first().map_or("", String::as_str);
        let in_crate = || PathKey::new(&[crate_name, symbol.name.as_str()]);
        match emission.action {
            Action::InactiveModule => state(TableName::InactiveModules, &key, 0),
            Action::Structural if !emission.conditional => {
                let place = u32::try_from(self.structural.len()).expect("fewer rows than bytes");
                state(TableName::StructuralTypes, &in_crate(), place);
                self.structural.push(Structural {
                    path: key,
                    keyed: keyed.clone(),
                });
            }
            Action::Structural | Action::Unavailable => {}
            Action::Module => {
                if emission.conditional {
                    state(TableName::ConditionalModules, &key, 0);
                }
                state(TableName::Types, &key, 0);
                state(TableName::Modules, &key, 0);
                return symbol.body_range.map(|body| InlineModule::new(path, body));
            }
            Action::Item(item) => {
                if symbol.container.is_some() {
                    let table = if RustSymbolKind::Field.matches(symbol.kind) {
                        TableName::Fields
                    } else {
                        TableName::Members
                    };
                    state(table, &key, 0);
                }
                if exported_macro(symbol) {
                    state(TableName::ExportedMacros, &in_crate(), 0);
                }
                match item {
                    Item::Member => {}
                    Item::Value => state(TableName::Values, &key, 0),
                    Item::Constant => state(TableName::ConstantsAndStatics, &key, 0),
                    Item::Type => state(TableName::Types, &key, 0),
                    Item::Method { place, object } => {
                        state(TableName::Methods, &key, place);
                        if object {
                            // A type alias can hide the object trait. Only declarations
                            // of the requested method can compete with a bound.
                            let marker = PathKey::new(&[
                                crate_name,
                                RustKeyword::Dyn.as_str(),
                                symbol.name.as_str(),
                            ]);
                            state(TableName::Members, &marker, 0);
                        }
                    }
                }
            }
        }
        None
    }

    /// States the module of the file in each crate.
    fn state_bases(&mut self) {
        let bases = std::iter::once(&self.own)
            .chain(&self.others)
            .filter(|paths| !paths.base.is_empty())
            .map(|paths| Statement {
                table: TableName::Bases,
                key: PathKey::new(&paths.base),
                ordinal: 0,
                place: 0,
            });
        self.statements.extend(bases);
    }
}

/// The rows of every file, by file and by key.
#[derive(Clone, Debug, Default, PartialEq)]
pub(in crate::static_resolution) struct StatedRows {
    files: SortedMap<ProjectPath, Arc<FileRows>>,
    /// The rows of the files with other placements, at these.
    placed: SortedMap<ProjectPath, Arc<PlacedRows>>,
    /// Only tables with rows.
    tables: BTreeMap<TableName, Rows>,
    /// The files at the root of each crate name's module tree.
    roots: BTreeMap<String, BTreeSet<ProjectPath>>,
    file_count: usize,
    used: usize,
    bytes: usize,
}

/// One statement a file adds or takes out. Edits of one key follow each other when sorted,
/// and a contributor is taken out before it is added again.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Edit<'rows> {
    table: TableName,
    key: &'rows PathKey,
    by: Contributor,
    added: bool,
}

/// `held` after the edits of its key, both sorted. One pass, however many there are.
fn edited(held: &[Contributor], edits: &[Edit<'_>]) -> Vec<Contributor> {
    let mut contributors = Vec::with_capacity(held.len().saturating_add(edits.len()));
    let mut held = held.iter().peekable();
    for edits in edits.chunk_by(|first, second| first.by == second.by) {
        let Some(last) = edits.last() else {
            continue;
        };
        let before = std::iter::from_fn(|| held.next_if(|held| **held < last.by));
        contributors.extend(before.cloned());
        held.next_if(|held| **held == last.by);
        if last.added {
            contributors.push(last.by.clone());
        }
    }
    contributors.extend(held.cloned());
    contributors
}

/// Sets or takes out what the file at `path` states; the rows before and after.
fn replace<R>(
    rows: &mut SortedMap<ProjectPath, Arc<R>>,
    path: &ProjectPath,
    current: Option<R>,
) -> [Option<Arc<R>>; 2] {
    let current = current.map(Arc::new);
    let earlier = match &current {
        Some(current) => rows.insert(path.clone(), Arc::clone(current)),
        None => rows.remove(path),
    };
    [earlier, current]
}

/// The other placements of each file several crates compile, in input order.
pub(super) type Placed<'source> = BTreeMap<&'source str, Vec<&'source StaticSource<'source>>>;

/// The sources of a publication, to which rows are bound.
#[derive(Clone, Copy)]
pub(super) struct Sources<'files, 'source> {
    pub(super) files: &'files BTreeMap<&'source str, File<'source>>,
    pub(super) placed: &'files Placed<'source>,
}

impl<'source> Sources<'_, 'source> {
    /// The file at `path` at one of its other placements, or at its own one.
    pub(super) fn source(
        self,
        path: &str,
        other: Option<usize>,
    ) -> Option<&'source StaticSource<'source>> {
        match other {
            Some(other) => self.placed.get(path)?.get(other).copied(),
            None => Some(self.files.get(path)?.document),
        }
    }

    /// Which placement `source` is: its position among the other ones of the file, or
    /// `Some(None)` for the own one.
    #[allow(clippy::option_option)]
    pub(super) fn placement(self, source: &StaticSource<'_>) -> Option<Option<usize>> {
        let same = |held: &StaticSource<'_>| {
            std::ptr::from_ref(held).addr() == std::ptr::from_ref(source).addr()
        };
        let path = source.path.as_str();
        if same(self.files.get(path)?.document) {
            return Some(None);
        }
        let mut others = self.placed.get(path)?.iter();
        others.position(|other| same(other)).map(Some)
    }

    fn bind(self, table: TableName, by: &Contributor) -> Option<Target<'source>> {
        let file = self.source(by.path.as_str(), other_placement(table, by.place))?;
        let symbol = file.facts.symbols().get(by.ordinal as usize)?;
        Some(Target { file, symbol })
    }

    pub(super) fn cell(self, table: TableName, by: &Contributor) -> Option<Cell> {
        let Target { file, symbol } = self.bind(table, by)?;
        Some(declared_cell(file.path.as_str(), file.placement, symbol))
    }
}

impl StatedRows {
    /// The rows after each file of `touched` stated its own again with `state`, which
    /// gives none for a file that is gone or left out. Without `previous`, `touched` names
    /// every file.
    pub(super) fn updated(
        previous: Option<&Self>,
        touched: &BTreeSet<ProjectPath>,
        state: impl Fn(&ProjectPath) -> Restated,
    ) -> Self {
        let mut rows = previous.cloned().unwrap_or_default();
        let mut replaced = Vec::with_capacity(touched.len());
        for path in touched {
            let Restated { own, placed } = state(path);
            let own = replace(&mut rows.files, path, own);
            let placed = replace(&mut rows.placed, path, placed);
            for (at, added) in [false, true].into_iter().enumerate() {
                if let Some(held) = &own[at] {
                    rows.charge_file(path, held, added);
                }
                if let Some(held) = &placed[at] {
                    rows.charge(held.used, held.bytes(path), added);
                }
            }
            replaced.push((path, own, placed));
        }
        let mut changes = Vec::new();
        for (path, own, placed) in &replaced {
            for (at, added) in [false, true].into_iter().enumerate() {
                let own = own[at].iter().map(|held| &held.statements);
                let placed = placed[at].iter().map(|held| &held.statements);
                let statements = own.chain(placed);
                changes.extend(statements.flat_map(|rows| edits(rows, path, added)));
            }
        }
        changes.sort_unstable();
        let groups = changes
            .chunk_by(|first, second| (first.table, first.key) == (second.table, second.key));
        if previous.is_none() {
            rows.tables = rows.first_tables(groups);
        } else {
            for group in groups {
                rows.edit(group);
            }
            rows.tables.retain(|_, table| !table.is_empty());
        }
        rows
    }

    /// The tables with the statements of every file. Sorted rows need no search.
    fn first_tables<'edits, 'rows: 'edits>(
        &self,
        groups: impl Iterator<Item = &'edits [Edit<'rows>]>,
    ) -> BTreeMap<TableName, Rows> {
        let mut tables = BTreeMap::<_, Vec<_>>::new();
        for group in groups {
            let Some(first) = group.first() else {
                continue;
            };
            if let Some(contributors) = self.contributors(first.table, edited(&[], group)) {
                let table = tables.entry(first.table).or_default();
                table.push((first.key.clone(), contributors));
            }
        }
        tables
            .into_iter()
            .map(|(table, rows)| (table, SortedMap::from_sorted(rows)))
            .collect()
    }

    /// Applies the edits of one key.
    fn edit(&mut self, group: &[Edit<'_>]) {
        let Some(first) = group.first() else {
            return;
        };
        let table = self.tables.get(&first.table);
        let held = table.and_then(|table| table.get(first.key));
        let contributors = edited(held.map_or(&[][..], Contributors::as_slice), group);
        // The path of a structural row may differ although the same declarations state it.
        let contributors = self.contributors(first.table, contributors);
        if contributors.as_ref() == held {
            return;
        }
        let table = self.tables.entry(first.table).or_default();
        match contributors {
            Some(contributors) => {
                table.insert(first.key.clone(), contributors);
            }
            None => {
                table.remove(first.key);
            }
        }
    }

    /// The row of `contributors`, with what is decided once for all its lookups. The files
    /// hold their current rows already.
    fn contributors(
        &self,
        table: TableName,
        contributors: Vec<Contributor>,
    ) -> Option<Contributors> {
        let one_path = table == TableName::StructuralTypes && self.at_one_path(&contributors);
        Contributors::of(contributors, one_path)
    }

    /// Whether structural rows of one key all lie at one path. Reads each row once.
    fn at_one_path(&self, contributors: &[Contributor]) -> bool {
        let mut rows = contributors.iter().map(|by| self.structural(by));
        let Some(Some(first)) = rows.next() else {
            return false;
        };
        rows.all(|row| row.is_some_and(|row| row.path == first.keyed))
    }

    fn structural(&self, by: &Contributor) -> Option<&Structural> {
        #[cfg(test)]
        tests::STRUCTURAL_READS.set(tests::STRUCTURAL_READS.get() + 1);
        let rows = self.files.get(by.path.as_str())?;
        rows.structural.get(by.place as usize)
    }

    /// Counts work and bytes in or out.
    fn charge(&mut self, used: usize, bytes: usize, added: bool) {
        for (total, part) in [(&mut self.used, used), (&mut self.bytes, bytes)] {
            *total = if added {
                total.saturating_add(part)
            } else {
                total.saturating_sub(part)
            };
        }
    }

    /// Counts the rows a file states at its own placement in or out.
    fn charge_file(&mut self, path: &ProjectPath, rows: &FileRows, added: bool) {
        self.charge(rows.used, rows.bytes(path), added);
        self.file_count = if added {
            self.file_count.saturating_add(1)
        } else {
            self.file_count.saturating_sub(1)
        };
        let [name] = rows.own.base.as_slice() else {
            return;
        };
        if added {
            let roots = self.roots.entry(name.clone()).or_default();
            roots.insert(path.clone());
        } else if let Some(roots) = self.roots.get_mut(name) {
            roots.remove(path);
            if roots.is_empty() {
                self.roots.remove(name);
            }
        }
    }

    /// The work of stating every row, the same for an update as for a build from every file.
    pub(super) const fn used(&self) -> usize {
        self.used
    }

    /// Whether the file at `path` has rows.
    pub(super) fn has(&self, path: &ProjectPath) -> bool {
        self.files.get(path).is_some()
    }

    /// The keys of `table` the file at `path` states at its own placement.
    pub(super) fn keys_of(&self, table: TableName, path: &str) -> impl Iterator<Item = &PathKey> {
        let own = self.files.get(path).map(|rows| &rows.statements);
        let placed = self.placed.get(path).map(|rows| &rows.statements);
        let statements = own.into_iter().chain(placed).flat_map(|rows| rows.iter());
        let stated = statements.filter(move |row| row.table == table);
        stated.map(|row| &row.key)
    }

    /// The number of files with rows.
    pub(in crate::static_resolution) const fn file_count(&self) -> usize {
        self.file_count
    }

    pub(super) const fn roots(&self) -> &BTreeMap<String, BTreeSet<ProjectPath>> {
        &self.roots
    }

    /// The bytes a publication is charged for the rows.
    pub(in crate::static_resolution) const fn bytes(&self) -> usize {
        self.bytes
    }

    pub(in crate::static_resolution) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
    ) -> (usize, T) {
        let (mut bytes, mut tracker) = self.files.retained_size(tracker, |_, rows, tracker| {
            retained_arc_material(rows, tracker, |rows, tracker| {
                let statements = rows
                    .statements
                    .iter()
                    .map(|row| row.key.0.len())
                    .fold(size_of_val(rows.statements.as_ref()), usize::saturating_add);
                (rows.heap_bytes().saturating_add(statements), tracker)
            })
        });
        let (placed, next) = self.placed.retained_size(tracker, |_, rows, tracker| {
            retained_arc_material(rows, tracker, |rows, tracker| {
                let statements = rows
                    .statements
                    .iter()
                    .map(|row| row.key.0.len())
                    .fold(size_of_val(rows.statements.as_ref()), usize::saturating_add);
                let list = size_of_val(rows.placements.as_ref());
                rows.placements.iter().fold(
                    (statements.saturating_add(list), tracker),
                    |(bytes, tracker), placement| {
                        let (held, tracker) = retained_arc_material(
                            placement,
                            tracker,
                            DocumentPlacement::retained_heap,
                        );
                        (bytes.saturating_add(held), tracker)
                    },
                )
            })
        });
        bytes = bytes.saturating_add(placed);
        tracker = next;
        for table in self.tables.values() {
            let (held, next) = table.retained_size(tracker, |_, contributors, tracker| {
                let many = match contributors {
                    Contributors::One(_) => 0,
                    Contributors::Many { by, .. } => size_of_val(by.as_ref()),
                };
                (many, tracker)
            });
            bytes = bytes.saturating_add(held);
            tracker = next;
        }
        (bytes, tracker)
    }

    pub(super) fn row<S: AsRef<str>>(
        &self,
        table: TableName,
        path: &[S],
    ) -> Option<&(PathKey, Contributors)> {
        self.tables.get(&table)?.find(PathKey::order(path))
    }

    /// Whether `table` has a row at `prefix` or below.
    pub(super) fn below(&self, table: TableName, prefix: &[String]) -> bool {
        let rows = self.tables.get(&table);
        rows.and_then(|rows| rows.first_from(PathKey::order(prefix)))
            .is_some_and(|(key, _)| key.starts_with(prefix))
    }

    /// The row at `key`, by a key of the same form.
    pub(super) fn row_at(
        &self,
        table: TableName,
        key: &PathKey,
    ) -> Option<&(PathKey, Contributors)> {
        self.tables.get(&table)?.find(|held| held.cmp(key))
    }

    pub(super) fn contributors_at(&self, table: TableName, key: &PathKey) -> Option<&Contributors> {
        self.tables.get(&table)?.get(key)
    }

    /// Every key of `table`.
    pub(super) fn keys(&self, table: TableName) -> impl Iterator<Item = &PathKey> {
        let rows = self.tables.get(&table);
        rows.into_iter().flat_map(Rows::iter).map(|(key, _)| key)
    }

    /// The row at `key` written out with `declared`; without cells, which no row that names
    /// a declaration is, where one is not known any more.
    fn cells(
        &self,
        table: TableName,
        key: &PathKey,
        declared: impl Fn(&Contributor) -> Option<Cell>,
    ) -> Option<Box<[Cell]>> {
        let contributors = self.contributors_at(table, key)?;
        let cells: Option<Vec<Cell>> = match table {
            TableName::Bases | TableName::ConditionalModules | TableName::InactiveModules => None,
            TableName::Methods | TableName::Guarded => {
                let methods = contributors.as_slice();
                std::iter::once(Some(Cell::Count(methods.len())))
                    .chain(methods.iter().map(declared))
                    .collect()
            }
            _ => match contributors.named() {
                Some(by) => declared(by).map(|cell| vec![cell]),
                None => Some(vec![Cell::Nothing]),
            },
        };
        Some(cells.unwrap_or_default().into_boxed_slice())
    }

    /// The rows that differ from those of `previous`, after the files at `touched` stated
    /// theirs again. `sources` are those of this publication.
    pub(super) fn changed_since(
        &self,
        previous: &Self,
        touched: &BTreeSet<ProjectPath>,
        sources: Sources<'_, '_>,
    ) -> ChangedRows {
        let mut changed = ChangedRows::default();
        for form in always_listed() {
            changed.cover(form);
        }
        let bases = |modules: &[FileModulePaths]| {
            let mut cells = Vec::new();
            for paths in modules {
                path_cells(&paths.base, &mut cells);
            }
            cells.into_boxed_slice()
        };
        let base = |rows: &Self, path: &ProjectPath| {
            let rows = rows.files.get(path)?;
            rows.selected
                .then(|| bases(std::slice::from_ref(&rows.own)))
        };
        let contexts = |rows: &Self, path: &ProjectPath| {
            let rows = rows.files.get(path)?;
            (!rows.others.is_empty()).then(|| bases(&rows.others))
        };
        let mut keys = BTreeSet::new();
        for path in touched {
            // A key stated twice keeps its first row before and its last row after.
            let facts = previous.files.get(path).map(|rows| rows.facts.upgrade());
            let before = facts
                .flatten()
                .map(|facts| previous.admissions(path, &facts));
            for (key, before) in before.unwrap_or_default() {
                changed.state_cells(TableName::ModuleAdmission, key, Some(before), None);
            }
            let file = sources.files.get(path.as_str());
            let after = file.map(|file| self.admissions(path, file.document.facts));
            for (key, after) in after.unwrap_or_default() {
                changed.state_cells(TableName::ModuleAdmission, key, None, Some(after));
            }
            changed.state_cells(
                TableName::Files,
                path.as_str().key(),
                base(previous, path),
                base(self, path),
            );
            changed.state_cells(
                TableName::CrateContexts,
                path.as_str().key(),
                contexts(previous, path),
                contexts(self, path),
            );
            for rows in [previous, self] {
                let own = rows.files.get(path).map(|rows| &rows.statements);
                let placed = rows.placed.get(path).map(|rows| &rows.statements);
                let statements = own.into_iter().chain(placed).flatten();
                keys.extend(statements.map(|row| (row.table, &row.key)));
            }
        }
        for (table, key) in keys {
            self.state_change(previous, (table, key), (touched, sources), &mut changed);
        }
        changed
    }

    /// Whether the configuration leaves open that each module of the file at `path` exists,
    /// whose rows were read from `facts`. Where the earlier facts are gone, every present
    /// module counts as changed.
    fn admissions(&self, path: &ProjectPath, facts: &SyntaxFacts) -> Vec<(Key, Box<[Cell]>)> {
        let Some(rows) = self.files.get(path) else {
            return Vec::new();
        };
        let symbols = facts.symbols().iter();
        symbols
            .filter(|symbol| RustSymbolKind::Module.matches(symbol.kind))
            .map(|symbol| {
                let open = rows.unavailable.binary_search(&symbol.item_range).is_ok();
                let cells = Box::from([Cell::Count(usize::from(open))]);
                (module_key(path.as_str(), symbol), cells)
            })
            .collect()
    }

    fn state_change(
        &self,
        previous: &Self,
        (table, key): (TableName, &PathKey),
        (touched, sources): (&BTreeSet<ProjectPath>, Sources<'_, '_>),
        changed: &mut ChangedRows,
    ) {
        let before = previous.cells(table, key, |by| {
            previous.earlier(table, by, (touched, sources))
        });
        let after = self.cells(table, key, |by| sources.cell(table, by));
        changed.state_cells(stated_form(table), owned_key(table, key), before, after);
    }

    /// The declaration an earlier row names. A file that states its rows again may have
    /// other facts now, so those the row was read from decide while the index holds them.
    pub(super) fn earlier(
        &self,
        table: TableName,
        by: &Contributor,
        (touched, sources): (&BTreeSet<ProjectPath>, Sources<'_, '_>),
    ) -> Option<Cell> {
        let place = (&by.path, other_placement(table, by.place), by.ordinal());
        self.earlier_at(place, (touched, sources), declared_cell)
    }

    /// What `read` gives for the declaration that had this place, in the file at the path
    /// and at that placement, in the earlier publication.
    pub(super) fn earlier_at<R>(
        &self,
        (path, other, ordinal): (&ProjectPath, Option<usize>, usize),
        earlier: (&BTreeSet<ProjectPath>, Sources<'_, '_>),
        read: impl FnOnce(&str, &DocumentPlacement, &SyntaxSymbol) -> R,
    ) -> Option<R> {
        let found = self.earlier_file((path, other), earlier, |facts, placement| {
            let symbol = facts.symbols().get(ordinal)?;
            Some(read(path.as_str(), placement, symbol))
        });
        found.flatten()
    }

    /// What `read` gives for the facts and the placement the file at `path` had in the
    /// earlier publication, at that placement.
    pub(super) fn earlier_file<R>(
        &self,
        (path, other): (&ProjectPath, Option<usize>),
        (touched, sources): (&BTreeSet<ProjectPath>, Sources<'_, '_>),
        read: impl FnOnce(&SyntaxFacts, &DocumentPlacement) -> R,
    ) -> Option<R> {
        let path = path.as_str();
        if !touched.contains(path) {
            let file = sources.source(path, other)?;
            return Some(read(file.facts, file.placement));
        }
        let (facts, placement) = if let Some(other) = other {
            let rows = self.placed.get(path)?;
            (&rows.facts, rows.placements.get(other)?.as_ref())
        } else {
            let rows = self.files.get(path)?;
            (&rows.facts, rows.placement.as_deref()?)
        };
        let facts = facts.upgrade()?;
        Some(read(&facts, placement))
    }

    /// Whether the configuration leaves open that the item at `range` of the file at `path`
    /// exists.
    pub(super) fn leaves_open(&self, path: &str, range: &ByteRange) -> bool {
        let rows = self.files.get(path);
        rows.is_some_and(|rows| rows.unavailable.binary_search(range).is_ok())
    }

    /// Fails unless this equals rows stated by every file, and `changed` lists exactly the
    /// keys whose rows differ from `previous`.
    #[cfg(test)]
    pub(super) fn check_update(
        &self,
        fresh: &Self,
        (previous, changed): (&Self, &ChangedRows),
        touched: &BTreeSet<ProjectPath>,
        sources: Sources<'_, '_>,
    ) {
        assert_eq!(self, fresh, "the stated rows after a change of {touched:?}");
        // No table answers for one of these forms again, so a pass that asked one would keep
        // its earlier result if the list left the form out.
        let others = [
            TableName::Files,
            TableName::CrateContexts,
            TableName::ModuleAdmission,
        ];
        for form in others
            .map(Form::from)
            .into_iter()
            .chain(TABLES.map(stated_form))
        {
            assert!(changed.covers(form), "{form:?}");
        }
        let mut expected = ChangedRows::default();
        for table in TABLES {
            let keys = [previous, self]
                .into_iter()
                .filter_map(|rows| rows.tables.get(&table))
                .flat_map(Rows::iter)
                .map(|(key, _)| key)
                .collect::<BTreeSet<_>>();
            for key in keys {
                self.state_change(previous, (table, key), (touched, sources), &mut expected);
            }
        }
        let rows = |changed: &ChangedRows| {
            changed
                .rows()
                .filter(|(form, _, _)| TABLES.contains(&form.table))
                .map(|(form, key, _)| (form, key.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            rows(changed),
            rows(&expected),
            "the changed rows after a change of {touched:?}"
        );
    }
}

/// The key as a lookup in `table` spells it.
pub(super) fn owned_key(table: TableName, key: &PathKey) -> Key {
    let mut path = key.to_path();
    if table == TableName::StructuralTypes
        && let [crate_name, name] = path.as_mut_slice()
    {
        return Key::Pair(std::mem::take(crate_name), std::mem::take(name));
    }
    Key::Path(path)
}

/// What a table states at a key.
#[derive(Clone, Copy)]
pub(super) enum Stated<'source> {
    Missing,
    /// Several declarations claim the key.
    Ambiguous,
    Declared(Target<'source>),
}

impl<'source> Stated<'source> {
    pub(super) const fn target(self) -> Option<Target<'source>> {
        match self {
            Self::Declared(target) => Some(target),
            Self::Missing | Self::Ambiguous => None,
        }
    }
}

pub(super) fn address<K, V>(row: &(K, V)) -> usize {
    std::ptr::from_ref(&row.0).addr()
}

/// A second address of the same row, for the table whose rows follow from it. No row starts
/// inside another one.
pub(super) fn second_address<K, V>(row: &(K, V)) -> usize {
    address(row).saturating_add(1)
}

/// The lookups in the tables no later stage adds to, recorded like those of a
/// [`Table`](crate::static_resolution::replay::lookups::Table).
impl<'source> Namespaces<'source> {
    /// The sources the rows are bound to.
    pub(super) fn sources(&self) -> Sources<'_, 'source> {
        Sources {
            files: &self.source_files.0,
            placed: &self.placed,
        }
    }

    pub(super) fn bind(&self, table: TableName, by: &Contributor) -> Option<Target<'source>> {
        self.sources().bind(table, by)
    }

    fn guarded_candidates(&self, path: &[String]) -> impl Iterator<Item = Target<'source>> + '_ {
        let row = self.stated.row(TableName::Guarded, path);
        record_row(TableName::Guarded.into(), path, row.map(address), |_| {});
        row.into_iter()
            .flat_map(|(_, by)| by.as_slice())
            .filter_map(|contributor| self.bind(TableName::Guarded, contributor))
    }

    /// The enabled definition cannot stand for a caller outside the build
    /// if a different definition of the same item could apply there.
    pub(in crate::static_resolution) fn has_alternative(
        &self,
        target: Target<'source>,
        possible: impl Fn(&crate::static_resolution::conditional_rust::Gate) -> bool,
    ) -> bool {
        let Some(path) = self.key_path(target) else {
            return false;
        };
        self.guarded_candidates(&path).any(|other| {
            other.symbol.kind == target.symbol.kind
                && !super::same_declaration(target, other)
                && self
                    .source_files
                    .get(other.file.path.as_str())
                    .and_then(|owner| owner.guard(other.symbol.item_range.start))
                    .is_some_and(&possible)
        })
    }

    /// Ask for the whole row even when none of today's declarations
    /// matches. A new alternative, or an edit of an existing predicate,
    /// can change the answer.
    pub(super) fn guarded(
        &self,
        file: &File<'source>,
        position: u64,
        path: &[String],
        table: TableName,
    ) -> Stated<'source> {
        let Some(source) = file.guard(position) else {
            return Stated::Missing;
        };
        let mut result = Stated::Missing;
        for target in self.guarded_candidates(path) {
            let declared = if std::ptr::eq(file.document, target.file) {
                file
            } else {
                let Some(other) = self.source_files.get(target.file.path.as_str()) else {
                    continue;
                };
                other
            };
            let symbol = target.symbol;
            if !declared
                .guard(symbol.item_range.start)
                .is_some_and(|required| source.permits(required))
            {
                continue;
            }
            let matches = match table {
                TableName::Modules => RustSymbolKind::Module.matches(symbol.kind),
                TableName::Types => {
                    (symbol.kinds.contains(&SymbolKind::Type)
                        || RustSymbolKind::Module.matches(symbol.kind))
                        && declared.is_module_item(symbol)
                }
                TableName::Values => {
                    RustSymbolKind::Variant.matches(symbol.kind)
                        || symbol.kinds.contains(&SymbolKind::Callable)
                            && declared.is_module_item(symbol)
                }
                TableName::ConstantsAndStatics => {
                    (RustSymbolKind::Constant.matches(symbol.kind)
                        || RustSymbolKind::Static.matches(symbol.kind))
                        && declared.is_module_item(symbol)
                }
                TableName::Fields => RustSymbolKind::Field.matches(symbol.kind),
                TableName::Members => symbol.container.is_some(),
                TableName::Methods => inherent_member(declared, symbol).is_some(),
                _ => false,
            };
            if matches {
                if !matches!(result, Stated::Missing) {
                    return Stated::Ambiguous;
                }
                result = Stated::Declared(target);
            }
        }
        result
    }

    /// The declaration `table` names at `path`.
    pub(super) fn stated(&self, table: TableName, path: &[String]) -> Stated<'source> {
        let stated = self.stated_at(table, path, path);
        if let Some(plain) = super::test_build::normal(path) {
            return self.test_declarations(stated, self.stated_at(table, &plain, plain.as_slice()));
        }
        stated
    }

    /// The type without a name of its own that implementations in the crate spell `name`.
    pub(super) fn structural_type(&self, crate_name: &str, name: &str) -> Option<Target<'source>> {
        let table = TableName::StructuralTypes;
        let found = self.stated_at(table, &[crate_name, name], &(crate_name, name));
        if let Some(plain) = crate_name.strip_suffix(super::test_build::TEST) {
            let other = self.stated_at(table, &[plain, name], &(plain, name));
            return self.test_declarations(found, other).target();
        }
        found.target()
    }

    fn stated_at<S: AsRef<str>, Q: Asked + ?Sized>(
        &self,
        table: TableName,
        path: &[S],
        asked: &Q,
    ) -> Stated<'source> {
        let found = self.stated.row(table, path);
        let stated = match found {
            None => Stated::Missing,
            Some((_, by)) => by
                .named()
                .and_then(|by| self.bind(table, by))
                .map_or(Stated::Ambiguous, Stated::Declared),
        };
        record_row(table.into(), asked, found.map(address), |state| {
            if let Stated::Declared(target) = stated {
                state(target.file.path.as_str());
            }
        });
        stated
    }

    /// Whether `table` has a row at `path`.
    pub(super) fn states(&self, table: TableName, path: &[String]) -> bool {
        if path
            .first()
            .is_some_and(|key| super::test_build::is_test(key))
            && table != TableName::InactiveModules
        {
            return !matches!(self.stated(table, path), Stated::Missing);
        }
        let found = self.stated.row(table, path);
        record_presence(stated_form(table), path, found.map(address));
        found.is_some()
    }

    /// Whether a file has its module at `prefix` or below, at any of its placements.
    pub(super) fn base_below(&self, prefix: &[String]) -> bool {
        record_below(TableName::Bases.into(), prefix);
        self.stated.below(TableName::Bases, prefix)
            || super::test_build::normal(prefix).is_some_and(|plain| self.base_below(&plain))
    }

    /// The module paths of the file at `path` in its own crate.
    pub(super) fn own_modules(&self, path: &str) -> Option<&FileModulePaths> {
        let found = self.stated.files.find(|held| held.as_str().cmp(path));
        record_row(TableName::Files.into(), path, found.map(address), |_| {});
        found
            .filter(|(_, rows)| rows.selected)
            .map(|(_, rows)| &rows.own)
    }

    /// Unlike ordinary names, scopes inside a guarded body are physical.
    pub(super) fn physical_modules(&self, path: &str) -> Option<&FileModulePaths> {
        super::record_declarations(path);
        self.stated.files.get(path).map(|rows| &rows.own)
    }

    /// The module paths of the file at `path` in each other crate that declares it.
    pub(super) fn context_modules(&self, path: &str) -> &[FileModulePaths] {
        let contexts = self
            .stated
            .files
            .get(path)
            .map(|rows| &rows.others)
            .filter(|others| !others.is_empty());
        let held = contexts.map(|others| std::ptr::from_ref(others).addr());
        record_row(TableName::CrateContexts.into(), path, held, |_| {});
        contexts.map_or(&[], Vec::as_slice)
    }

    /// Whether the configuration leaves open that `target` exists.
    pub(super) fn left_open(&self, target: Target<'source>) -> bool {
        let path = target.file.path.as_str();
        // Each additional placement already excluded its own inactive and
        // unknown items. The primary file can have different features.
        self.source_files
            .0
            .get(path)
            .is_none_or(|file| std::ptr::eq(file.document, target.file))
            && self.stated.leaves_open(path, &target.symbol.item_range)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell as Counter;

    use super::*;

    thread_local! {
        /// How often this thread read a structural row.
        pub(super) static STRUCTURAL_READS: Counter<usize> = const { Counter::new(0) };
    }

    const PAIR: [&str; 2] = ["app", "(A,B)"];

    /// A file with one implementation of the type `(A, B)` at each of `paths`.
    fn blocks<'path>(paths: impl Iterator<Item = &'path [&'path str]>) -> Restated {
        let structural = paths
            .map(|path| Structural {
                path: PathKey::new(path),
                keyed: PathKey::new(path),
            })
            .collect::<Vec<_>>();
        let statements = (0..).zip(&structural).map(|(place, _)| Statement {
            table: TableName::StructuralTypes,
            key: PathKey::new(&PAIR),
            ordinal: place,
            place,
        });
        let own = FileRows {
            selected: true,
            own: FileModulePaths::new(vec!["app".to_owned()], Vec::new()),
            others: Vec::new(),
            unavailable: Box::default(),
            statements: statements.collect(),
            used: structural.len(),
            structural: structural.into(),
            facts: Weak::new(),
            placement: None,
        };
        Restated {
            own: Some(own),
            placed: None,
        }
    }

    fn named(rows: &StatedRows) -> Option<(&str, u32)> {
        let (_, by) = rows.row(TableName::StructuralTypes, &PAIR)?;
        by.named().map(|by| (by.path.as_str(), by.ordinal))
    }

    #[test]
    fn thousands_of_blocks_of_one_type_are_compared_once() {
        const BLOCKS: usize = 4_000;
        let path = ProjectPath::new("src/lib.rs").expect("path");
        let touched = BTreeSet::from([path]);
        let of = |count| blocks(std::iter::repeat_n(&PAIR[..], count));
        let start = STRUCTURAL_READS.get();
        let reads = || STRUCTURAL_READS.get() - start;

        let rows = StatedRows::updated(None, &touched, |_| of(BLOCKS));
        assert_eq!(reads(), BLOCKS);
        assert_eq!(rows.used(), BLOCKS);

        for _ in 0..BLOCKS {
            assert_eq!(named(&rows), Some(("src/lib.rs", 0)));
        }
        let key = PathKey::new(&PAIR);
        rows.cells(TableName::StructuralTypes, &key, |_| None);
        assert_eq!(reads(), BLOCKS, "a lookup compares no blocks");

        let more = StatedRows::updated(Some(&rows), &touched, |_| of(BLOCKS + 1));
        assert_eq!(reads(), 2 * BLOCKS + 1);
        let fresh = StatedRows::updated(None, &touched, |_| of(BLOCKS + 1));
        assert_eq!(more, fresh);
    }

    #[test]
    fn a_moved_block_of_a_shared_type_decides_its_row_again() {
        const ELSEWHERE: [&str; 3] = ["app", "inner", "(A,B)"];
        let paths = ["src/a.rs", "src/b.rs"].map(|path| ProjectPath::new(path).expect("path"));
        let all = BTreeSet::from(paths.clone());
        let second = BTreeSet::from([paths[1].clone()]);
        let one = |path: &'static [&'static str]| blocks(std::iter::once(path));
        let together = StatedRows::updated(None, &all, |_| one(&PAIR));
        assert_eq!(named(&together), Some(("src/a.rs", 0)));

        // The declarations that state the key stay the same; only the path of one differs.
        let apart = StatedRows::updated(Some(&together), &second, |_| one(&ELSEWHERE));
        assert_eq!(named(&apart), None);
        let back = StatedRows::updated(Some(&apart), &second, |_| one(&PAIR));
        assert_eq!(back, together);

        let left = StatedRows::updated(Some(&apart), &second, |_| Restated::default());
        assert_eq!(named(&left), Some(("src/a.rs", 0)));
    }

    struct Part<'a>(&'a str, &'a Counter<usize>);

    impl AsRef<str> for Part<'_> {
        fn as_ref(&self) -> &str {
            self.1.set(self.1.get() + 1);
            self.0
        }
    }

    #[test]
    fn empty_tables_record_misses_without_encoding_the_path() {
        use crate::static_resolution::replay::{askers::Question, record_step};
        use crate::static_resolution::rust::Imports;

        let reads = Counter::new(0);
        let path = ["a"; 128].map(|name| Part(name, &reads));
        let table = SortedMap::<PathKey, ()>::default();
        for end in 1..=path.len() {
            assert!(table.find(PathKey::order(&path[..end])).is_none());
            assert!(table.first_from(PathKey::order(&path[..end])).is_none());
        }
        let imports = Imports::default();
        let missing = vec!["app".to_owned(), "missing".to_owned()];
        let ((), questions) = record_step("src/main.rs", &Arc::default(), || {
            assert!(imports.at(&missing).is_none());
        });
        let expected = Question::Row(TableName::Imports.into(), Key::Path(missing));
        assert!(
            questions
                .expect("recorded")
                .as_slice()
                .iter()
                .any(|q| **q == expected)
        );
        assert_eq!(reads.get(), 0);
    }

    #[test]
    fn looking_up_a_path_reads_its_names_independently_of_the_number_of_rows() {
        let rows = (0..12_000)
            .map(|at| (PathKey::new(&["app", "inner", &format!("item{at:05}")]), at))
            .collect();
        let table = SortedMap::from_sorted(rows);
        for (last, expected) in [("item08001", Some(8001)), ("item08001a", None)] {
            let reads = Counter::new(0);
            let path = ["app", "inner", last].map(|part| Part(part, &reads));
            let found = table.find(PathKey::order(&path));
            assert_eq!(found.map(|(_, at)| *at), expected);
            assert!(reads.get() <= 2 * path.len(), "{} name reads", reads.get());
        }
    }

    #[test]
    fn keys_sort_and_match_as_lists_of_segments() {
        let paths = [
            vec!["app"],
            vec!["app", "a"],
            vec!["app", "a", "b"],
            vec!["app", "a b"],
            vec!["app", "ab"],
            vec!["app", "é"],
            vec!["app@src/main.rs", "a"],
            vec!["apps"],
        ]
        .map(|path| path.into_iter().map(str::to_owned).collect::<Vec<_>>());
        for first in &paths {
            let key = PathKey::new(first);
            assert_eq!(&key.to_path(), first);
            for second in &paths {
                assert_eq!(key.cmp(&PathKey::new(second)), first.cmp(second));
                assert_eq!(PathKey::order(second)(&key), first.cmp(second));
                assert_eq!(key.starts_with(second), first.starts_with(second));
            }
        }
    }
}
