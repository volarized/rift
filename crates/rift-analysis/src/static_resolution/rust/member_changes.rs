//! The rows that differ in the tables that follow from the types the files name: members,
//! methods, types of fields, and return owners.
//!
//! No table holds these rows. Each lookup reads the results of the declaring file, so the
//! rows that can differ are those of the files an update reached and those at the paths
//! their members come to. A type counts as another one when its declaration is written
//! differently, not when it only moved.
//!
//! A step that asks for the position of a name learned it from the declaration there. Where
//! an edit of the file moves the name, adds it or takes it out, the step runs again for the
//! place it asked for (`EditedFile::reaches`) or for the path it found the declaration at.
//! So these positions are not listed, which keeps an edit of a function body out of the
//! list. A name that stays where it was can still gain or lose its type, by a `use` below
//! it: that is listed.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_protocol::identity::SymbolAddress;
use rift_syntax::{ByteRange, StaticFacts, SyntaxFacts, SyntaxSymbol};

use super::super::replay::changed_rows::ChangedRows;
use super::super::replay::lookups::{Asked, Cell, Key, TableName, declared_cell, written_out};
use super::Namespaces;
use super::member_rows::{EarlierMembers, Found, MemberBy, MemberRows, Reached};
use super::members::{TypeOwner, TypePlace, TypeRows};
use super::returns::ReadRows;
use super::stated_rows::{Contributors, PathKey, Sources, owned_key};

/// The tables of this module.
const MEMBERS: [TableName; 7] = [
    TableName::Members,
    TableName::Methods,
    TableName::FieldTypes,
    TableName::ContextFieldTypes,
    TableName::ReturnOwners,
    TableName::SharedReturnOwners,
    TableName::ContextReturnOwners,
];

/// The tables with one row for a reference type or a wrapper, by its position.
const WRAPPERS: [TableName; 2] = [TableName::LocalDeref, TableName::Referents];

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

/// The types of one file by the names of the declarations, and where each is written.
type Named<'rows> = BTreeMap<ByteRange, (&'rows TypeOwner, Option<ByteRange>)>;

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
                fields.map(|(name, owner)| (name, (owner, None))).collect()
            }
            Self::Returns => facts.static_facts().map_or_else(Named::new, |facts| {
                let returns = rows.returns(facts);
                returns
                    .map(|(name, written, owner)| (name, (owner, Some(written))))
                    .collect()
            }),
        }
    }

    /// Every name that can have a type.
    fn names(self, facts: &SyntaxFacts) -> Vec<ByteRange> {
        match self {
            Self::Fields => {
                let symbols = facts.symbols().iter();
                symbols.filter_map(|symbol| symbol.name_range).collect()
            }
            Self::Returns => {
                let declared = facts.static_facts().map(StaticFacts::declared_types);
                let names = declared.into_iter().flatten().map(|(name, _)| *name);
                names.collect()
            }
        }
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
        types
            .own
            .field(by.ordinal())
            .map_or(Self::Missing, Self::Type)
    }

    const fn is_there(self) -> bool {
        !matches!(self, Self::Missing)
    }
}

/// The places of the declarations that stand in `present` where the file at the path and that
/// placement had them in the earlier publication. `place` gives the one of a declaration.
fn unmoved(
    EarlierMembers { rows, touched }: EarlierMembers<'_>,
    sources: Sources<'_, '_>,
    at: (&ProjectPath, Option<usize>),
    present: &SyntaxFacts,
    place: impl Fn(&SyntaxSymbol) -> Option<ByteRange>,
) -> BTreeSet<ByteRange> {
    let placed = |symbol: &SyntaxSymbol| Some((place(symbol)?, symbol.qualified_name.clone()));
    let present = present.symbols().iter().filter_map(placed);
    let present = present.collect::<BTreeSet<_>>();
    let earlier = rows
        .stated
        .earlier_file(at, (touched, sources), |facts, _| {
            let kept = facts.symbols().iter().filter_map(placed);
            let kept = kept.filter(|placed| present.contains(placed));
            kept.map(|(range, _)| range).collect()
        });
    earlier.unwrap_or_default()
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
    key: &'read dyn Fn(ByteRange) -> Key,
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
                MemberBy::Stated(by) => (&by.path, None, by.ordinal()),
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

    /// Lists the types of the fields the reached files declare, read in their own crates.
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
        let Some(before) = self.earlier_types(path, listed) else {
            // Any name can have had a type.
            let names = file.map_or_else(Vec::new, |file| listed.naming.names(file.facts));
            for name in names {
                let [before, after] = differing(true, after.contains_key(&name));
                changed.state_cells(listed.table, (listed.key)(name), before, after);
            }
            return;
        };
        let is_edited = self.earlier.touched.contains(path);
        let unmoved = file
            .filter(|_| is_edited)
            .map(|file| {
                let at = (path, position);
                unmoved(self.earlier, sources, at, file.facts, |symbol| {
                    symbol.name_range
                })
            })
            .unwrap_or_default();
        for name in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            let (before, after) = (before.get(name), after.get(name));
            let is_kept = match (before, after) {
                (Some((before, earlier)), Some((after, written))) => {
                    earlier == written && self.is_same(before, after)
                }
                _ => is_edited && !unmoved.contains(name),
            };
            if !is_kept {
                let [before, after] = differing(before.is_some(), after.is_some());
                changed.state_cells(listed.table, (listed.key)(*name), before, after);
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
            key: &|name| (file, name).key(),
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
                    key: &|name| (file, context, name).key(),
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
                key: &|name| (file, module, name).key(),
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
            let rows = files.entry(key.0.into()).or_default();
            rows.push((TableName::LocalDeref, key.key(), written_out(row)));
        }
        for (key, row) in namespaces.referents.prepared_rows() {
            let rows = files.entry(key.0.into()).or_default();
            rows.push((TableName::Referents, key.key(), written_out(row)));
        }
        Self(files)
    }

    /// Lists the rows that differ from the `earlier` ones. The rows of an edited file that are
    /// the same in the same order only moved, unless one of them belongs to a declaration
    /// that stands where it was: another declaration has its row now.
    pub(super) fn list_changes(
        &self,
        earlier: &Self,
        (members, sources): (EarlierMembers<'_>, Sources<'_, '_>),
        changed: &mut ChangedRows,
    ) {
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
            let rows = |held: Option<&Vec<WrapperRow>>| held.cloned().unwrap_or_default();
            let (before, after) = (rows(before), rows(after));
            let is_moved = members.touched.get(&**path).is_some_and(|path| {
                let written = |rows: &[WrapperRow]| {
                    let rows = rows.iter();
                    rows.map(|(table, _, cells)| (*table, cells.clone()))
                        .collect::<Vec<_>>()
                };
                let Some(file) = sources.source(path.as_str(), None) else {
                    return false;
                };
                written(&before) == written(&after) && {
                    let item = |symbol: &SyntaxSymbol| Some(symbol.item_range);
                    let unmoved = unmoved(members, sources, (path, None), file.facts, item);
                    let moves = |(old, new): (&WrapperRow, &WrapperRow)| {
                        let mut places = [&old.1, &new.1].into_iter().filter_map(Key::site);
                        old.1 == new.1 || !places.any(|(_, place)| unmoved.contains(&place))
                    };
                    before.iter().zip(&after).all(moves)
                }
            });
            if is_moved {
                continue;
            }
            for (table, key, cells) in before {
                changed.state_cells(table, key, Some(cells), None);
            }
            for (table, key, cells) in after {
                changed.state_cells(table, key, None, Some(cells));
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
