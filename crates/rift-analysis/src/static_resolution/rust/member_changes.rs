//! The rows that differ in the tables that follow from the types the files name: members,
//! methods, types of fields, and return owners.
//!
//! No table holds these rows. Each lookup reads the results of the declaring file, so the
//! rows that can differ are those of the files an update reached and those at the paths
//! their members come to. A type counts as another one when its declaration is written
//! differently, not when it only moved.
//!
//! The type a callable or a field declares has its row under the name and the ordinal of the
//! declaration. So an edit lists the declarations whose type it changes, adds or takes away,
//! and none that it only moves.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::SymbolKind;
use rift_syntax::{RustSymbolKind, SyntaxFacts, SyntaxSymbol};

use super::super::replay::changed_rows::ChangedRows;
use super::super::replay::lookups::{
    Asked, Cell, DeclarationKey, Key, TableName, declared_cell, written_out,
};
use super::Namespaces;
use super::member_rows::{EarlierMembers, Found, MemberBy, MemberRows, Reached};
use super::members::{TypeOwner, TypePlace, TypeRows};
use super::returns::ReadRows;
use super::stated_rows::{Contributors, PathKey, owned_key};

/// The tables of this module.
const MEMBERS: [TableName; 10] = [
    TableName::TraitImplementations,
    TableName::AdditionalTraits,
    TableName::PointerTraits,
    TableName::Members,
    TableName::Methods,
    TableName::FieldTypes,
    TableName::ContextFieldTypes,
    TableName::ReturnOwners,
    TableName::SharedReturnOwners,
    TableName::ContextReturnOwners,
];

/// The tables with one row for a reference type or a wrapper.
const WRAPPERS: [TableName; 3] = [
    TableName::LocalDeref,
    TableName::Referents,
    TableName::ReferenceOwners,
];

/// Whether `rows` names every differing row of the tables that follow from the types the
/// files name. No other table can answer for these again.
pub(in crate::static_resolution) fn lists_members(rows: &ChangedRows) -> bool {
    MEMBERS
        .into_iter()
        .chain(WRAPPERS)
        .all(|table| rows.covers(table))
}

/// What stands for a row that differs, before and after.
fn differing(before: bool, after: bool) -> [Option<Box<[Cell]>>; 2] {
    let cells = |at| Box::from([Cell::Count(at)]);
    [before.then(|| cells(0)), after.then(|| cells(1))]
}

/// The member at a path, its declaration written out by `cell`.
fn member_cells(found: Found<'_>, cell: impl Fn(MemberBy<'_>) -> Cell) -> Option<Box<[Cell]>> {
    match found {
        Found::Missing => None,
        Found::Ambiguous => Some(Box::from([Cell::Nothing])),
        Found::One(by) => Some(Box::from([cell(by)])),
    }
}

/// The methods at a path, their declarations written out by `cell`.
fn method_cells(
    found: &[MemberBy<'_>],
    cell: impl Fn(MemberBy<'_>) -> Cell,
) -> Option<Box<[Cell]>> {
    let cells = std::iter::once(Cell::Count(found.len()));
    let cells = cells.chain(found.iter().map(|by| cell(*by)));
    (!found.is_empty()).then(|| cells.collect())
}

/// A declaration of a file by its qualified name and its ordinal there.
type InFile = (String, usize);

/// The types the declarations of one file name.
type Named<'rows> = BTreeMap<InFile, &'rows TypeOwner>;

fn in_file(symbol: &SyntaxSymbol) -> InFile {
    (symbol.qualified_name.clone(), symbol.declaration_ordinal)
}

#[derive(Clone, Copy)]
enum Naming {
    Fields,
    Returns,
}

impl Naming {
    fn types<'rows>(self, rows: &'rows ReadRows, facts: &SyntaxFacts) -> Named<'rows> {
        match self {
            Self::Fields => {
                let fields = rows.fields(facts);
                fields
                    .map(|(field, owner)| (in_file(field), owner))
                    .collect()
            }
            Self::Returns => {
                let returns = rows.returns(facts);
                returns
                    .map(|(callable, owner)| (in_file(callable), owner))
                    .collect()
            }
        }
    }

    /// Every declaration that can have a type.
    fn declarations(self, facts: &SyntaxFacts) -> impl Iterator<Item = InFile> {
        let symbols = facts.symbols().iter().filter(move |symbol| {
            let is_callable = symbol.kinds.contains(&SymbolKind::Callable);
            RustSymbolKind::Field.matches(symbol.kind)
                || (matches!(self, Self::Returns) && is_callable)
        });
        symbols.map(in_file)
    }
}

/// The type of a field in one publication.
#[derive(Clone, Copy)]
enum FieldRow<'rows> {
    Missing,
    /// The results of the file were not held.
    Unknown,
    Type(&'rows TypeOwner),
}

impl<'rows> FieldRow<'rows> {
    fn at(rows: MemberRows<'rows>, key: &PathKey) -> Self {
        let stated = rows.stated.contributors_at(TableName::Fields, key);
        let Some(by) = stated.and_then(Contributors::named) else {
            return Self::Missing;
        };
        let Some(types) = rows.types.rows(by.path.as_str()) else {
            return Self::Unknown;
        };
        types.stated_field(by).map_or(Self::Missing, Self::Type)
    }

    const fn is_there(self) -> bool {
        !matches!(self, Self::Missing)
    }
}

/// One update of the types the files name.
struct Update<'rows, 'source> {
    namespaces: &'rows Namespaces<'source>,
    earlier: EarlierMembers<'rows>,
    reached: &'rows Reached,
}

/// A list of types in the results of one file.
struct Listed<'read> {
    table: TableName,
    naming: Naming,
    /// The placement whose facts give the names, with its module; `None` for the own one of
    /// the file.
    placement: Option<(usize, &'read SymbolAddress)>,
    read: &'read dyn Fn(&TypeRows) -> Option<&ReadRows>,
    key: &'read dyn Fn(DeclarationKey<'_>) -> Key,
}

impl<'rows> Update<'rows, '_> {
    /// Whether two types are the same declaration in the same crate, written the same.
    fn is_same(&self, before: &TypeOwner, after: &TypeOwner) -> bool {
        if matches!(before, TypeOwner::Unplaced) || matches!(after, TypeOwner::Unplaced) {
            return false;
        }
        let member = before.member();
        let differs = |path| self.reached.associated.contains(path);
        if member != after.member() || member.is_some_and(differs) {
            return false;
        }
        match (before.place(), after.place()) {
            (None, None) => true,
            (Some(before), Some(after)) => {
                let earlier = self.earlier_type(before);
                before.ended() == after.ended()
                    && earlier.is_some()
                    && earlier == self.present_type(after)
            }
            _ => false,
        }
    }

    fn earlier_type(&self, place: &TypePlace) -> Option<Cell> {
        let EarlierMembers { rows, touched } = self.earlier;
        let at = (&place.file, place.placement, place.ordinal);
        let sources = self.namespaces.sources();
        rows.stated
            .earlier_at(at, (touched, sources), declared_cell)
    }

    fn present_type(&self, place: &TypePlace) -> Option<Cell> {
        let path = place.file.as_str();
        let file = self.namespaces.sources().source(path, place.placement)?;
        let symbol = file.facts.symbols().get(place.ordinal)?;
        Some(declared_cell(path, file.placement, symbol))
    }

    /// Lists the members and methods at the reached paths.
    fn list_members(&self, changed: &mut ChangedRows) {
        let EarlierMembers { rows, touched } = self.earlier;
        let present = self.namespaces.member_rows();
        let sources = self.namespaces.sources();
        let before = |by: MemberBy<'_>| {
            let at = match by {
                MemberBy::Stated(by) => (&by.path, by.member_placement(), by.ordinal()),
                MemberBy::Method(by) => (&by.path, None, by.ordinal()),
                MemberBy::Placed(member) => (&member.path, Some(member.placement), member.ordinal),
            };
            let cell = rows
                .stated
                .earlier_at(at, (touched, sources), declared_cell);
            cell.unwrap_or(Cell::Count(0))
        };
        let after = |by: MemberBy<'_>| {
            let target = self.namespaces.bind_member(by);
            target.map_or(Cell::Count(1), |target| {
                declared_cell(
                    target.file.path.as_str(),
                    target.file.placement,
                    target.symbol,
                )
            })
        };
        for path in &self.reached.members {
            changed.state_cells(
                TableName::Members,
                owned_key(TableName::Members, path),
                member_cells(rows.member(path), before),
                member_cells(present.member(path), after),
            );
            changed.state_cells(
                TableName::Methods,
                owned_key(TableName::Methods, path),
                method_cells(&rows.methods(path), before),
                method_cells(&present.methods(path), after),
            );
        }
    }

    /// Lists the types of the fields the reached files declare, read in their own crates
    /// and at their other placements.
    fn list_fields(&self, changed: &mut ChangedRows) {
        let earlier = self.earlier.rows;
        let present = self.namespaces.member_rows();
        let mut keys = BTreeSet::new();
        for path in &self.reached.files {
            for rows in [earlier.stated, present.stated] {
                keys.extend(rows.keys_of(TableName::Fields, path.as_str()));
            }
        }
        for key in keys {
            let (before, after) = (FieldRow::at(earlier, key), FieldRow::at(present, key));
            if let (FieldRow::Type(before), FieldRow::Type(after)) = (before, after)
                && self.is_same(before, after)
            {
                continue;
            }
            let [before, after] = differing(before.is_there(), after.is_there());
            let key = owned_key(TableName::Fields, key);
            changed.state_cells(TableName::FieldTypes, key, before, after);
        }
    }

    /// The types `listed` had in the file at `path`; `None` when they are not known.
    fn earlier_types(&self, path: &ProjectPath, listed: &Listed<'_>) -> Option<Named<'rows>> {
        let EarlierMembers { rows, touched } = self.earlier;
        if rows.types.owners(path.as_str()).is_none() {
            return Some(Named::new());
        }
        let Some(types) = (listed.read)(rows.types.rows(path.as_str())?) else {
            return Some(Named::new());
        };
        let earlier = (touched, self.namespaces.sources());
        let at = (path, listed.placement.map(|(position, _)| position));
        let found = rows.stated.earlier_file(at, earlier, |facts, placement| {
            // The placements of an edited file can stand in another order.
            let module = listed.placement.map(|(_, module)| module);
            let is_same = module.is_none_or(|module| placement.module() == Some(module));
            is_same.then(|| listed.naming.types(types, facts))
        });
        found.flatten()
    }

    fn list_types(&self, path: &ProjectPath, listed: &Listed<'_>, changed: &mut ChangedRows) {
        let sources = self.namespaces.sources();
        let position = listed.placement.map(|(position, _)| position);
        let file = sources.source(path.as_str(), position);
        let types = self.namespaces.types.rows(path.as_str());
        let types = file.zip(types.and_then(listed.read));
        let after = types.map_or_else(Named::new, |(file, types)| {
            listed.naming.types(types, file.facts)
        });
        let mut list = |(name, ordinal): &InFile| {
            // Two placements can stand for one key, so each states another row than before.
            let [before, after] = differing(true, true);
            let key = (listed.key)((path.as_str(), name.as_str(), *ordinal));
            changed.state_cells(listed.table, key, before, after);
        };
        let Some(before) = self.earlier_types(path, listed) else {
            // Any declaration can have had a type. A step that asked for one that is gone
            // asked for its name as well.
            let present = file.map(|file| listed.naming.declarations(file.facts));
            present.into_iter().flatten().for_each(|at| list(&at));
            return;
        };
        for declaration in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            let types = before.get(declaration).zip(after.get(declaration));
            if !types.is_some_and(|(before, after)| self.is_same(before, after)) {
                list(declaration);
            }
        }
    }

    /// Lists the types of the callables of the file at `path`, and in each other crate that
    /// compiles it those of its fields as well.
    fn list_positions(&self, path: &ProjectPath, changed: &mut ChangedRows) {
        let file = path.as_str();
        let own = Listed {
            table: TableName::ReturnOwners,
            naming: Naming::Returns,
            placement: None,
            read: &|types| Some(&types.own),
            key: &|at| at.key(),
        };
        self.list_types(path, &own, changed);
        let types = [self.earlier.rows.types, self.namespaces.types.as_ref()];
        let types = types.map(|types| types.rows(file));
        let contexts = types.map(|types| types.map_or(0, |types| types.contexts.len()));
        for context in 0..contexts[0].max(contexts[1]) {
            let tables = [
                (TableName::ContextReturnOwners, Naming::Returns),
                (TableName::ContextFieldTypes, Naming::Fields),
            ];
            for (table, naming) in tables {
                let listed = Listed {
                    table,
                    naming,
                    placement: None,
                    read: &|types| types.contexts.get(context),
                    key: &|at| (at, context).key(),
                };
                self.list_types(path, &listed, changed);
            }
        }
        // A file with other placements than before counts as edited, so only the present
        // placements matter.
        let placed = self.namespaces.placed.get(file).into_iter().flatten();
        for (placement, document) in placed.enumerate() {
            let Some(module) = document.placement.module() else {
                continue;
            };
            let listed = Listed {
                table: TableName::SharedReturnOwners,
                naming: Naming::Returns,
                placement: Some((placement, module)),
                read: &|types| types.placed.get(placement),
                key: &|at| (at, module).key(),
            };
            self.list_types(path, &listed, changed);
        }
    }
}

impl Namespaces<'_> {
    /// Lists the rows that differ from the `earlier` ones, among those `reached` names.
    pub(super) fn list_member_changes(
        &self,
        earlier: EarlierMembers<'_>,
        reached: &Reached,
        changed: &mut ChangedRows,
    ) {
        for table in MEMBERS {
            changed.cover(table);
        }
        let update = Update {
            namespaces: self,
            earlier,
            reached,
        };
        update.list_members(changed);
        for (key, file) in &reached.implementations {
            let cells = |rows: &MemberRows<'_>| {
                rows.landings
                    .implementations
                    .get(key)
                    .and_then(|rows| rows.get(file))
                    .map(|row| written_out(&row.to_vec()))
            };
            changed.state_cells(
                TableName::TraitImplementations,
                Key::Path(key.member(file.as_str()).to_path()),
                cells(&earlier.rows),
                cells(&self.member_rows()),
            );
        }
        for key in &reached.additional_traits {
            let cells = |rows: &MemberRows<'_>| {
                rows.landings
                    .additional_traits
                    .get(key)
                    .filter(|row| row.foreign != [0; 2])
                    .map(written_out)
            };
            changed.state_cells(
                TableName::AdditionalTraits,
                Key::Path(key.to_path()),
                cells(&earlier.rows),
                cells(&self.member_rows()),
            );
        }
        for key in &reached.pointer_traits {
            let cells =
                |rows: &MemberRows<'_>| rows.landings.pointer_traits.get(key).map(written_out);
            changed.state_cells(
                TableName::PointerTraits,
                Key::Path(key.to_path()),
                cells(&earlier.rows),
                cells(&self.member_rows()),
            );
        }
        update.list_fields(changed);
        for path in &reached.files {
            update.list_positions(path, changed);
        }
    }

    /// Fails unless `changed` names every row that differs when any file and any path can be
    /// another one.
    #[cfg(test)]
    pub(super) fn check_member_changes(
        &self,
        earlier: EarlierMembers<'_>,
        reached: &Reached,
        changed: &ChangedRows,
    ) {
        let present = self.member_rows();
        let files = [earlier.rows.types, present.types].into_iter();
        let files = files.flat_map(super::members::FileTypes::every_owner);
        let members = [earlier.rows, present].into_iter();
        let every = Reached {
            files: files.map(|(path, _)| path.clone()).collect(),
            members: members.flat_map(MemberRows::every_path).collect(),
            associated: reached.associated.clone(),
            pointer_traits: [earlier.rows.landings, present.landings]
                .into_iter()
                .flat_map(|rows| rows.pointer_traits.iter().map(|(key, ())| key.clone()))
                .collect(),
            additional_traits: [earlier.rows.landings, present.landings]
                .into_iter()
                .flat_map(|rows| rows.additional_traits.iter().map(|(key, _)| key.clone()))
                .collect(),
            implementations: [earlier.rows.landings, present.landings]
                .into_iter()
                .flat_map(|rows| {
                    rows.implementations.iter().flat_map(|(key, files)| {
                        files
                            .iter()
                            .map(move |(file, _)| (key.clone(), file.clone()))
                    })
                })
                .collect(),
        };
        let mut expected = ChangedRows::default();
        self.list_member_changes(earlier, &every, &mut expected);
        for (form, key, row) in expected.rows() {
            let mut listed = changed.of(form);
            assert!(
                listed.any(|(listed, _)| listed == key),
                "{form:?} {key:?} differs: {row:?}"
            );
        }
    }
}

/// The rows of the reference types and of the wrappers in one publication, by the file that
/// declares them. Every publication makes these tables anew, and their earlier rows tell the
/// next one which of them differ.
#[derive(Debug, Default)]
pub(in crate::static_resolution) struct WrapperRows(BTreeMap<Box<str>, Vec<WrapperRow>>);

type WrapperRow = (TableName, Key, Box<[Cell]>);

impl WrapperRows {
    pub(super) fn of(namespaces: &Namespaces<'_>) -> Self {
        let mut files = BTreeMap::<Box<str>, Vec<WrapperRow>>::new();
        for (key, row) in namespaces.local_deref.prepared_rows() {
            let rows = files.entry(key.0.0.into()).or_default();
            rows.push((TableName::LocalDeref, key.key(), written_out(row)));
        }
        for (key, row) in namespaces.referents.prepared_rows() {
            let rows = files.entry(key.0.into()).or_default();
            rows.push((TableName::Referents, key.key(), written_out(row)));
        }
        for (key, row) in namespaces.reference_owners.prepared_rows() {
            let rows = files.entry(key.0.into()).or_default();
            rows.push((TableName::ReferenceOwners, key.key(), written_out(row)));
        }
        Self(files)
    }

    /// Lists the rows that differ from the `earlier` ones.
    pub(super) fn list_changes(&self, earlier: &Self, changed: &mut ChangedRows) {
        for table in WRAPPERS {
            changed.cover(table);
        }
        for path in self
            .0
            .keys()
            .chain(earlier.0.keys())
            .collect::<BTreeSet<_>>()
        {
            let (before, after) = (earlier.0.get(path), self.0.get(path));
            if before == after {
                continue;
            }
            for (table, key, cells) in before.into_iter().flatten() {
                changed.state_cells(*table, key.clone(), Some(cells.clone()), None);
            }
            for (table, key, cells) in after.into_iter().flatten() {
                changed.state_cells(*table, key.clone(), None, Some(cells.clone()));
            }
        }
    }

    /// The bytes a publication is charged for the rows.
    pub(in crate::static_resolution) fn bytes(&self) -> usize {
        let files = self.0.iter().map(|(path, rows)| {
            let rows = rows.iter().map(|(_, key, cells)| {
                let heap = cells.iter().map(Cell::heap_bytes);
                size_of::<WrapperRow>()
                    .saturating_add(key.heap_bytes())
                    .saturating_add(size_of_val(cells.as_ref()))
                    .saturating_add(heap.fold(0, usize::saturating_add))
            });
            size_of::<(Box<str>, Vec<WrapperRow>)>()
                .saturating_add(path.len())
                .saturating_add(rows.fold(0, usize::saturating_add))
        });
        files.fold(0, usize::saturating_add)
    }
}
