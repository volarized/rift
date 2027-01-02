//! The members and methods at the path of the type they belong to.
//!
//! A file states a member of an implementation under the module the implementation lies in,
//! and the member belongs to the type the implementation names. Where both paths are the
//! same, a lookup finds the stated row itself. Only the members that belong elsewhere are
//! listed by the path they come to ([`Landings`]), so an edit changes the lists of its own
//! files, and nothing goes through the members of all files.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use get_size2::GetSizeTracker;
use rift_core::ProjectPath;
use rift_protocol::read::SymbolKind;
use rift_protocol::retained_arc_material;

use super::super::replay::askers::Form;
use super::super::replay::lookups::{
    Cell, Key, TableName, declared_cell, record_presence, record_row,
};
use super::super::replay::unobserved;
use super::members::{FileOwners, FileTypes, Implemented};
use super::sorted_map::SortedMap;
use super::stated_rows::{
    Contributor, Contributors, PathKey, STATED, StatedRows, address, second_address,
};
use super::trait_implementations::Implementation;
use super::{Method, Namespaces, Row, Target, record_declaration};

/// The tables whose rows come to the path of the type.
const MEMBER_TABLES: [TableName; 2] = [TableName::Members, TableName::Methods];

/// A method of an implementation in a file at one of its other placements.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct PlacedMember {
    pub(super) path: ProjectPath,
    /// The position among the other placements of the file.
    pub(super) placement: usize,
    /// The place among the declarations of the file.
    pub(super) ordinal: usize,
    /// The place among the implementations of the file.
    implementation: usize,
}

/// Counts of applicable implementations, updated by each reached file alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct AdditionalTraits {
    pub(super) foreign: [usize; 2],
}

impl Row for AdditionalTraits {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.extend(self.foreign.map(Cell::Count));
    }
}

/// The members that belong to a type at another path than the one they are stated at.
#[derive(Clone, Debug, Default)]
pub(in crate::static_resolution) struct Landings {
    /// The stated paths of the members that come to a path from elsewhere, in order.
    moved: SortedMap<PathKey, Arc<[PathKey]>>,
    /// The methods of other placements at a path, in order. No file states these.
    placed: SortedMap<PathKey, Arc<[PlacedMember]>>,
    pub(super) implementations: SortedMap<PathKey, SortedMap<ProjectPath, Arc<[Implementation]>>>,
    pub(super) additional_traits: SortedMap<PathKey, AdditionalTraits>,
    pub(super) pointer_traits: SortedMap<PathKey, ()>,
    /// The type behind each path of an associated type that an implementation is written
    /// for. A path without an entry leads to no type.
    associated: SortedMap<PathKey, PathKey>,
    /// The bytes of the two lists.
    bytes: usize,
}

/// The bytes one item of a list at `path` takes, with the place of the list.
fn listed_bytes<T>(path: &PathKey) -> usize {
    size_of::<(PathKey, Arc<[T]>)>()
        .saturating_add(size_of::<T>())
        .saturating_add(path.bytes())
}

/// Adds `item` to the sorted list at `path`; gives whether it was not there.
fn put_in<T: Ord + Clone>(
    rows: &mut SortedMap<PathKey, Arc<[T]>>,
    path: &PathKey,
    item: &T,
) -> bool {
    let held = rows.get(path).map_or(&[][..], |held| held);
    let Err(at) = held.binary_search(item) else {
        return false;
    };
    let (before, after) = held.split_at(at);
    let items = before.iter().chain([item]).chain(after);
    let items = items.cloned().collect::<Arc<[T]>>();
    rows.insert(path.clone(), items);
    true
}

/// Takes `item` out of the list at `path`; gives whether it was there.
fn take_out<T: Ord + Clone>(
    rows: &mut SortedMap<PathKey, Arc<[T]>>,
    path: &PathKey,
    item: &T,
) -> bool {
    let held = rows.get(path).map_or(&[][..], |held| held);
    if held.binary_search(item).is_err() {
        return false;
    }
    let left = held.iter().filter(|held| *held != item);
    let left = left.cloned().collect::<Arc<[T]>>();
    if left.is_empty() {
        rows.remove(path);
    } else {
        rows.insert(path.clone(), left);
    }
    true
}

impl Landings {
    fn charge<T>(&mut self, path: &PathKey, added: bool) {
        let bytes = listed_bytes::<T>(path);
        self.bytes = if added {
            self.bytes.saturating_add(bytes)
        } else {
            self.bytes.saturating_sub(bytes)
        };
    }

    /// Lets the members stated at `from` come to the paths `now` instead of `earlier`.
    fn relocate(&mut self, from: &PathKey, earlier: &BTreeSet<PathKey>, now: &BTreeSet<PathKey>) {
        for path in earlier.difference(now).filter(|path| *path != from) {
            if take_out(&mut self.moved, path, from) {
                self.charge::<PathKey>(path, false);
            }
        }
        for path in now.difference(earlier).filter(|path| *path != from) {
            if put_in(&mut self.moved, path, from) {
                self.charge::<PathKey>(path, true);
            }
        }
    }

    /// The same for the methods of one file at its other placements.
    fn replace(&mut self, earlier: &[(PathKey, PlacedMember)], now: &[(PathKey, PlacedMember)]) {
        for (path, member) in earlier {
            if take_out(&mut self.placed, path, member) {
                self.charge::<PlacedMember>(path, false);
            }
        }
        for (path, member) in now {
            if put_in(&mut self.placed, path, member) {
                self.charge::<PlacedMember>(path, true);
            }
        }
    }

    pub(super) fn replace_implementations(
        &mut self,
        file: &ProjectPath,
        earlier: &[(PathKey, Implementation)],
        now: &[(PathKey, Implementation)],
        reached: &mut BTreeSet<(PathKey, ProjectPath)>,
    ) {
        let mut changes = BTreeMap::new();
        for (path, item) in earlier {
            changes
                .entry(path)
                .or_insert_with(|| (Vec::new(), Vec::new()))
                .0
                .push(item);
        }
        for (path, item) in now {
            changes
                .entry(path)
                .or_insert_with(|| (Vec::new(), Vec::new()))
                .1
                .push(item);
        }
        for (path, (old, new)) in changes {
            if old == new {
                continue;
            }
            reached.insert((path.clone(), file.clone()));
            let mut rows = self.implementations.get(path).cloned().unwrap_or_default();
            let bytes = |items: &[&Implementation]| {
                if items.is_empty() {
                    return 0;
                }
                items.iter().fold(
                    path.bytes()
                        + file.as_str().len()
                        + size_of::<(ProjectPath, Arc<[Implementation]>)>(),
                    |n, item| n.saturating_add(item.bytes()),
                )
            };
            self.bytes = self
                .bytes
                .saturating_sub(bytes(&old))
                .saturating_add(bytes(&new));
            if new.is_empty() {
                rows.remove(file);
            } else {
                rows.insert(file.clone(), new.into_iter().cloned().collect());
            }
            if rows.is_empty() {
                self.implementations.remove(path);
            } else {
                self.implementations.insert(path.clone(), rows);
            }
        }
    }

    fn replace_additional_traits(
        &mut self,
        earlier: &[(PathKey, [bool; 2])],
        now: &[(PathKey, [bool; 2])],
    ) {
        for (path, item) in earlier {
            self.change_additional_trait(path, *item, false);
        }
        for (path, item) in now {
            self.change_additional_trait(path, *item, true);
        }
    }

    fn change_additional_trait(&mut self, path: &PathKey, builds: [bool; 2], added: bool) {
        let earlier = self.additional_traits.get(path).copied();
        let mut counts = earlier.unwrap_or_default();
        for (count, active) in counts.foreign.iter_mut().zip(builds) {
            if active {
                *count = if added {
                    count.checked_add(1).expect("implementation count")
                } else {
                    count.checked_sub(1).expect("retained implementation")
                };
            }
        }
        let present = counts.foreign != [0; 2];
        let bytes = size_of::<(PathKey, AdditionalTraits)>().saturating_add(path.bytes());
        if present {
            self.additional_traits.insert(path.clone(), counts);
            if earlier.is_none() {
                self.bytes = self.bytes.saturating_add(bytes);
            }
        } else {
            self.additional_traits.remove(path);
            if earlier.is_some() {
                self.bytes = self.bytes.saturating_sub(bytes);
            }
        }
    }

    /// The bytes a publication is charged for the lists.
    pub(in crate::static_resolution) fn bytes(&self) -> usize {
        let associated = self.associated.iter().map(|(path, owner)| {
            size_of::<(PathKey, PathKey)>()
                .saturating_add(path.bytes())
                .saturating_add(owner.bytes())
        });
        associated.fold(self.bytes, usize::saturating_add)
    }

    pub(in crate::static_resolution) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
    ) -> (usize, T) {
        let (moved, tracker) = self.moved.retained_size(tracker, |path, from, tracker| {
            let (list, tracker) = retained_arc_material(from, tracker, |_, tracker| (0, tracker));
            (list.saturating_add(path.bytes()), tracker)
        });
        let (placed, tracker) = self.placed.retained_size(tracker, |path, placed, tracker| {
            let (list, tracker) = retained_arc_material(placed, tracker, |_, tracker| (0, tracker));
            (list.saturating_add(path.bytes()), tracker)
        });
        let (implementations, tracker) =
            self.implementations
                .retained_size(tracker, |path, rows, tracker| {
                    let (list, tracker) = rows.retained_size(tracker, |file, items, tracker| {
                        let (bytes, tracker) =
                            retained_arc_material(items, tracker, |items, tracker| {
                                (
                                    items
                                        .iter()
                                        .map(|item| {
                                            item.bytes().saturating_sub(size_of::<Implementation>())
                                        })
                                        .sum(),
                                    tracker,
                                )
                            });
                        (bytes.saturating_add(file.as_str().len()), tracker)
                    });
                    (list.saturating_add(path.bytes()), tracker)
                });
        let (traits, tracker) = self
            .additional_traits
            .retained_size(tracker, |path, _, tracker| (path.bytes(), tracker));
        let (pointers, tracker) = self
            .pointer_traits
            .retained_size(tracker, |path, (), tracker| (path.bytes(), tracker));
        let associated = |path: &PathKey, owner: &PathKey, tracker| {
            (path.bytes().saturating_add(owner.bytes()), tracker)
        };
        let (associated, tracker) = self.associated.retained_size(tracker, associated);
        let bytes = moved
            .saturating_add(placed)
            .saturating_add(associated)
            .saturating_add(implementations)
            .saturating_add(traits)
            .saturating_add(pointers);
        (bytes, tracker)
    }

    /// Fails unless these are the lists of a build from nothing. A path no implementation
    /// is written for any more may still have its associated type here.
    #[cfg(test)]
    pub(super) fn check(&self, fresh: &Self) {
        let moved = |held: &Self| held.moved.iter().cloned().collect::<Vec<_>>();
        assert_eq!(
            moved(self),
            moved(fresh),
            "the members that belong elsewhere"
        );
        let placed = |held: &Self| held.placed.iter().cloned().collect::<Vec<_>>();
        assert_eq!(
            placed(self),
            placed(fresh),
            "the methods of other placements"
        );
        assert_eq!(self.additional_traits, fresh.additional_traits);
        assert_eq!(self.pointer_traits, fresh.pointer_traits);
        assert_eq!(
            self.implementations, fresh.implementations,
            "implemented traits"
        );
        assert_eq!(self.bytes, fresh.bytes, "the bytes of the lists");
        for (path, owner) in fresh.associated.iter() {
            assert_eq!(self.associated.get(path), Some(owner), "{path:?}");
        }
    }
}

/// What tells where the members of a publication belong.
#[derive(Clone, Copy)]
struct Belonging<'rows> {
    stated: &'rows StatedRows,
    types: &'rows FileTypes,
    associated: &'rows SortedMap<PathKey, PathKey>,
}

impl<'rows> Belonging<'rows> {
    /// The path of the type an implementation is written for.
    fn owner(self, implemented: &'rows Implemented) -> Option<&'rows PathKey> {
        match implemented {
            Implemented::Type(owner) => Some(owner),
            Implemented::Member(path) => self.associated.get(path),
            Implemented::Unknown => None,
        }
    }

    fn implemented(self, by: &Contributor) -> Option<&'rows Implemented> {
        self.types
            .owners(by.path.as_str())?
            .implemented(by.ordinal())
    }

    /// The type a member comes to; `None` for one that stays where it is stated. Only a
    /// method comes to the type behind an associated type.
    fn member_owner(self, by: &Contributor) -> Option<&'rows PathKey> {
        if by.member_placement().is_some() {
            return None;
        }
        match self.implemented(by)? {
            Implemented::Type(owner) => Some(owner),
            Implemented::Member(_) | Implemented::Unknown => None,
        }
    }

    /// The type a method belongs to; `None` for one of a type that is not known, which no
    /// lookup finds.
    fn method_owner(self, by: &Contributor) -> Option<&'rows PathKey> {
        self.owner(self.implemented(by)?)
    }

    /// Every path that a row stated at `from` comes to.
    fn ends(self, from: &PathKey) -> BTreeSet<PathKey> {
        let members = self.stated.contributors_at(TableName::Members, from);
        let member = members.and_then(|members| self.member_owner(members.named()?));
        let methods = self.stated.contributors_at(TableName::Methods, from);
        let methods = methods.map_or(&[][..], Contributors::as_slice);
        let owners = methods.iter().filter_map(|by| self.method_owner(by));
        let owners = member.into_iter().chain(owners);
        owners.map(|owner| owner.member(from.name())).collect()
    }

    fn implementations(self, path: &ProjectPath) -> Vec<(PathKey, Implementation)> {
        self.types
            .owners(path.as_str())
            .into_iter()
            .flat_map(|owners| owners.provided.iter())
            .filter_map(|kept| {
                Some((
                    self.owner(&kept.owner)?.clone(),
                    kept.implementation.clone(),
                ))
            })
            .collect()
    }

    fn pointers(self, path: &ProjectPath) -> BTreeSet<PathKey> {
        self.types
            .owners(path.as_str())
            .into_iter()
            .flat_map(|owners| owners.provided.iter())
            .flat_map(|kept| kept.pointers.iter().cloned())
            .collect()
    }

    fn additional_traits(self, path: &ProjectPath) -> Vec<(PathKey, [bool; 2])> {
        self.types
            .owners(path.as_str())
            .into_iter()
            .flat_map(|owners| owners.provided.iter())
            .flat_map(|kept| kept.additional.iter().cloned())
            .collect()
    }

    /// The methods of the file at `path` at its other placements, with the paths they come to.
    fn placed(self, path: &ProjectPath) -> Vec<(PathKey, PlacedMember)> {
        let owners = self.types.owners(path.as_str());
        let placed = owners.map_or(&[][..], |owners| &owners.placed);
        let mut members = Vec::new();
        for (placement, methods) in placed.iter().enumerate() {
            for method in methods {
                let Some(owner) = self.owner(&method.implemented) else {
                    continue;
                };
                let member = PlacedMember {
                    path: path.clone(),
                    placement,
                    ordinal: method.ordinal,
                    implementation: method.implementation,
                };
                members.push((owner.member(&method.name), member));
            }
        }
        members
    }
}

/// One declaration of a member.
#[derive(Clone, Copy)]
pub(super) enum MemberBy<'rows> {
    Stated(&'rows Contributor),
    // A method's place is the ordinal of its impl, not a file placement.
    Method(&'rows Contributor),
    Placed(&'rows PlacedMember),
}

/// The member at a path.
#[derive(Clone, Copy)]
pub(super) enum Found<'rows> {
    Missing,
    /// Several declarations claim the path.
    Ambiguous,
    One(MemberBy<'rows>),
}

impl<'rows> Found<'rows> {
    /// With one more row, which names one declaration or several.
    const fn and(self, by: Option<MemberBy<'rows>>) -> Self {
        match (self, by) {
            (Self::Missing, Some(by)) => Self::One(by),
            _ => Self::Ambiguous,
        }
    }
}

/// The members and methods of one publication, by the path of their type.
#[derive(Clone, Copy)]
pub(super) struct MemberRows<'rows> {
    pub(super) stated: &'rows StatedRows,
    pub(super) types: &'rows FileTypes,
    pub(super) landings: &'rows Landings,
}

impl<'rows> MemberRows<'rows> {
    fn belonging(self) -> Belonging<'rows> {
        Belonging {
            stated: self.stated,
            types: self.types,
            associated: &self.landings.associated,
        }
    }

    fn moved(self, path: &PathKey) -> &'rows [PathKey] {
        self.landings.moved.get(path).map_or(&[], |from| from)
    }

    fn placed(self, path: &PathKey) -> &'rows [PlacedMember] {
        self.landings.placed.get(path).map_or(&[], |placed| placed)
    }

    /// The member at `path` among those at the own placements of the files.
    pub(super) fn own_member(self, path: &PathKey) -> Found<'rows> {
        let rows = self.belonging();
        let mut found = Found::Missing;
        if let Some(stated) = self.stated.contributors_at(TableName::Members, path) {
            let named = stated.named();
            let owner = named.and_then(|by| rows.member_owner(by));
            if owner.is_none_or(|owner| path.is_member(owner, path.name())) {
                found = found.and(named.map(MemberBy::Stated));
            }
        }
        for from in self.moved(path) {
            let stated = self.stated.contributors_at(TableName::Members, from);
            let Some(by) = stated.and_then(Contributors::named) else {
                continue;
            };
            let owner = rows.member_owner(by);
            if owner.is_some_and(|owner| path.is_member(owner, from.name())) {
                found = found.and(Some(MemberBy::Stated(by)));
            }
        }
        found
    }

    /// The member at `path`.
    pub(super) fn member(self, path: &PathKey) -> Found<'rows> {
        let placed = self.placed(path).iter();
        placed.fold(self.own_member(path), |found, member| {
            found.and(Some(MemberBy::Placed(member)))
        })
    }

    /// The methods at `path`: those the files state, in the order of the stated paths, and
    /// then those of other placements. A declaration that several crates compile counts once.
    pub(super) fn methods(self, path: &PathKey) -> Vec<MemberBy<'rows>> {
        let rows = self.belonging();
        let moved = self.moved(path);
        let (before, after) = moved.split_at(moved.partition_point(|from| from < path));
        let mut methods = Vec::<&'rows Contributor>::new();
        for from in before.iter().chain([path]).chain(after) {
            let Some(stated) = self.stated.contributors_at(TableName::Methods, from) else {
                continue;
            };
            for by in stated.as_slice() {
                let owner = rows.method_owner(by);
                let is_here = owner.is_some_and(|owner| path.is_member(owner, from.name()));
                let is_same =
                    |held: &&Contributor| held.path == by.path && held.ordinal() == by.ordinal();
                if is_here && !methods.iter().any(is_same) {
                    methods.push(by);
                }
            }
        }
        let placed = self.placed(path).iter().map(MemberBy::Placed);
        let stated = methods.into_iter().map(MemberBy::Method);
        stated.chain(placed).collect()
    }

    /// An address that stands for `path` in `table`, where the table has a row there. The
    /// stated row has one of its own, and the lists of [`Landings`] serve both tables.
    fn held_at(self, table: TableName, path: &PathKey) -> Option<usize> {
        fn listed<T>(row: &(PathKey, Arc<[T]>), table: TableName) -> usize {
            if table == TableName::Members {
                address(row)
            } else {
                second_address(row)
            }
        }
        if let Some(row) = self.stated.row_at(table, path) {
            return Some(second_address(row));
        }
        let order = |key: &PathKey| key.cmp(path);
        let moved = self.landings.moved.find(order);
        moved.map(|row| listed(row, table)).or_else(|| {
            let placed = self.landings.placed.find(order);
            placed.map(|row| listed(row, table))
        })
    }

    /// Every path a member can be at.
    #[cfg(test)]
    pub(super) fn every_path(self) -> BTreeSet<PathKey> {
        let stated = MEMBER_TABLES.into_iter();
        let stated = stated.flat_map(|table| self.stated.keys(table));
        let moved = self.landings.moved.iter().map(|(path, _)| path);
        let placed = self.landings.placed.iter().map(|(path, _)| path);
        stated.chain(moved).chain(placed).cloned().collect()
    }
}

/// The members of the earlier publication, with what differs since.
#[derive(Clone, Copy)]
pub(super) struct EarlierMembers<'rows> {
    pub(super) rows: MemberRows<'rows>,
    /// The files that stated their rows again.
    pub(super) touched: &'rows BTreeSet<ProjectPath>,
}

/// What an update of the members reached.
#[derive(Default)]
pub(super) struct Reached {
    /// The files whose fields or callables can stand for other types.
    pub(super) files: BTreeSet<ProjectPath>,
    /// The paths where a member can be another one.
    pub(super) members: BTreeSet<PathKey>,
    /// The paths where an associated type differs.
    pub(super) associated: BTreeSet<PathKey>,
    pub(super) implementations: BTreeSet<(PathKey, ProjectPath)>,
    pub(super) additional_traits: BTreeSet<PathKey>,
    pub(super) pointer_traits: BTreeSet<PathKey>,
}

/// An associated type written out, with whether the configuration leaves it open.
type AssociatedCell = (Cell, bool);

impl<'source> Namespaces<'source> {
    pub(super) fn member_rows(&self) -> MemberRows<'_> {
        MemberRows {
            stated: &self.stated,
            types: &self.types,
            landings: &self.landings,
        }
    }

    /// The declaration `by` stands for.
    pub(super) fn bind_member(&self, by: MemberBy<'_>) -> Option<Target<'source>> {
        match by {
            MemberBy::Stated(by) => self.bind(TableName::Members, by),
            MemberBy::Method(by) => self.bind(TableName::Methods, by),
            MemberBy::Placed(member) => {
                let path = member.path.as_str();
                let file = self.sources().source(path, Some(member.placement))?;
                let symbol = file.facts.symbols().get(member.ordinal)?;
                Some(Target { file, symbol })
            }
        }
    }

    pub(super) fn bind_method(&self, by: MemberBy<'_>) -> Option<Method<'source>> {
        let target = self.bind_member(by)?;
        let place = match by {
            MemberBy::Method(by) => by.implementation(),
            MemberBy::Stated(_) => return None,
            MemberBy::Placed(member) => member.implementation,
        };
        let implementations = target.file.facts.static_facts()?.inherent_impls();
        Some(Method {
            target,
            implementation: implementations.get(place)?,
            implementation_file: target.file.path.as_str(),
            provided: None,
            conditional: false,
        })
    }

    /// The associated type at `path`, where no item has the path. What this reads belongs to
    /// the row that names the path, so nothing is recorded.
    pub(super) fn associated_type_at(&self, path: &PathKey) -> Option<Target<'source>> {
        let Found::One(by) = self.member_rows().own_member(path) else {
            return None;
        };
        let target = self.bind_member(by)?;
        let is_there = target.symbol.kinds.contains(&SymbolKind::Type)
            && unobserved(|| {
                !self.has_item(TableName::Types, &path.to_path()) && self.available(target)
            });
        is_there.then_some(target)
    }

    /// The one member at `path`. Before the types of the files are known this is the member
    /// a file states there.
    pub(super) fn member_at(&self, path: &[String]) -> Option<Target<'source>> {
        let key = PathKey::new(path);
        let (held, found) = self.held_member(&key);
        let target = match found {
            Found::One(by) => self.bind_member(by),
            Found::Missing | Found::Ambiguous => None,
        };
        record_row(self.member_form(TableName::Members), path, held, |state| {
            if let Some(target) = target {
                state(target.file.path.as_str());
            }
        });
        if let Some(plain) = super::test_build::normal(path) {
            let common = self
                .member_at(&plain)
                .filter(|target| self.in_test_build(*target));
            if common.is_some() && target.is_some() {
                return None;
            }
            return target.or(common);
        }
        target
    }

    /// Whether any member is at `path`.
    pub(super) fn has_member(&self, path: &[String]) -> bool {
        if path
            .first()
            .is_some_and(|name| super::test_build::is_test(name))
        {
            return self.member_at(path).is_some();
        }
        let (held, _) = self.held_member(&PathKey::new(path));
        record_presence(self.member_form(TableName::Members), path, held);
        held.is_some()
    }

    fn held_member(&self, path: &PathKey) -> (Option<usize>, Found<'_>) {
        if self.member_stage == STATED {
            let row = self.stated.row_at(TableName::Members, path);
            let found = row.map_or(Found::Missing, |(_, stated)| {
                Found::Missing.and(stated.named().map(MemberBy::Stated))
            });
            return (row.map(address), found);
        }
        let rows = self.member_rows();
        let found = rows.member(path);
        let held = match found {
            Found::Missing => None,
            Found::Ambiguous | Found::One(_) => rows.held_at(TableName::Members, path),
        };
        (held, found)
    }

    /// Whether any method is at `path`.
    pub(super) fn has_method(&self, path: &[String]) -> bool {
        let key = PathKey::new(path);
        let held = if self.member_stage == STATED {
            let row = self.stated.row_at(TableName::Methods, &key);
            row.map(address)
        } else {
            let rows = self.member_rows();
            let held = rows.held_at(TableName::Methods, &key);
            held.filter(|_| !rows.methods(&key).is_empty())
        };
        record_presence(self.member_form(TableName::Methods), path, held);
        held.is_some()
            || super::test_build::normal(path).is_some_and(|plain| self.has_method(&plain))
    }

    /// The methods at `path`; none where no method is. Its readers go on to the methods
    /// themselves and to the headers of their implementations, and an edit of a header
    /// touches each method below it.
    pub(super) fn methods_at(&self, path: &[String]) -> Vec<Method<'source>> {
        let mut methods = self.declared_methods_at(path);
        let plain = super::test_build::normal(path);
        if let Some(plain) = &plain {
            methods.extend(self.declared_methods_at(plain));
        }
        let admitted = |method: &Method<'source>| {
            if plain.is_some() {
                self.in_test_build(method.target)
                    && self
                        .source_files
                        .0
                        .get(method.implementation_file)
                        .is_some_and(|file| {
                            file.rust_admission(method.implementation.type_path.start)
                                .test
                                == Some(true)
                        })
            } else {
                !self.test_only(method.target)
            }
        };
        // Only overrides in this build can replace the trait body. A test
        // override can belong to an implementation under the ordinary key.
        methods.retain(admitted);
        self.add_default_methods(path, &mut methods);
        if let Some(plain) = &plain {
            self.add_default_methods(plain, &mut methods);
        }
        methods.retain(admitted);
        methods
    }

    fn declared_methods_at(&self, path: &[String]) -> Vec<Method<'source>> {
        let key = PathKey::new(path);
        let rows = self.member_rows();
        let methods = rows.methods(&key).into_iter();
        let methods = methods.filter_map(|by| self.bind_method(by));
        let methods = methods.collect::<Vec<_>>();
        let held = rows.held_at(TableName::Methods, &key);
        let held = held.filter(|_| !methods.is_empty());
        record_row(self.member_form(TableName::Methods), path, held, |state| {
            for method in &methods {
                state(method.target.file.path.as_str());
            }
        });
        for method in &methods {
            record_declaration(method.target);
        }
        methods
    }

    const fn member_form(&self, table: TableName) -> Form {
        Form {
            table,
            stage: self.member_stage,
        }
    }

    /// Finds the members that belong elsewhere than they are stated: from the `earlier`
    /// lists, where there are some, but for the members of the files at `reached`, whose
    /// types can differ. The types of the files are those of this publication already.
    pub(super) fn place_members(
        &mut self,
        earlier: Option<EarlierMembers<'_>>,
        reached: BTreeSet<ProjectPath>,
    ) -> Reached {
        let types = Arc::clone(&self.types);
        let stated = Arc::clone(&self.stated);
        let held = earlier.map(|earlier| earlier.rows.landings.clone());
        self.landings = Arc::new(held.unwrap_or_default());
        let mut found = Reached {
            files: reached,
            ..Reached::default()
        };
        // The members come to their types first: an associated type is one of them.
        let associated = self.landings.associated.clone();
        let now = Belonging {
            stated: &stated,
            types: &types,
            associated: &associated,
        };
        let before = earlier.map(|earlier| earlier.rows.belonging());
        if let Some(before) = before {
            for path in &found.files {
                for rows in [before.stated, now.stated] {
                    let keys = MEMBER_TABLES.into_iter();
                    for from in keys.flat_map(|table| rows.keys_of(table, path.as_str())) {
                        self.relocate(from, (before, now), &mut found.members);
                    }
                }
            }
        } else {
            let keys = MEMBER_TABLES.into_iter();
            for from in keys.flat_map(|table| stated.keys(table)) {
                let ends = now.ends(from);
                self.landings_mut().relocate(from, &BTreeSet::new(), &ends);
            }
        }

        let differing = self.place_associated(earlier, &mut found);
        let associated = self.landings.associated.clone();
        let settled = Belonging {
            associated: &associated,
            ..now
        };
        let mut placed = found.files.clone();
        if earlier.is_none() || !differing.is_empty() {
            let is_differing = |implemented: &Implemented| match implemented {
                Implemented::Member(path) => differing.contains(path),
                Implemented::Type(_) | Implemented::Unknown => false,
            };
            for (path, owners) in types.every_owner() {
                if owners.every().any(is_differing) {
                    for from in stated.keys_of(TableName::Methods, path.as_str()) {
                        self.relocate(from, (now, settled), &mut found.members);
                    }
                    placed.insert(path.clone());
                } else if earlier.is_none() {
                    placed.insert(path.clone());
                }
            }
        }
        for path in placed {
            self.replace_file_members(&path, before, settled, &mut found);
        }
        if !found.associated.is_empty() {
            let files = types.files_with_member(&found.associated);
            found.files.extend(files.into_iter().cloned());
        }
        found
    }

    fn replace_file_members(
        &mut self,
        path: &ProjectPath,
        before: Option<Belonging<'_>>,
        now: Belonging<'_>,
        found: &mut Reached,
    ) {
        let earlier = before.map_or_else(Vec::new, |before| before.placed(path));
        let placed = now.placed(path);
        found
            .members
            .extend(earlier.iter().chain(&placed).map(|(path, _)| path.clone()));
        self.landings_mut().replace(&earlier, &placed);
        let earlier = before.map_or_else(Vec::new, |before| before.implementations(path));
        let current = now.implementations(path);
        self.landings_mut().replace_implementations(
            path,
            &earlier,
            &current,
            &mut found.implementations,
        );
        let earlier = before.map_or_else(Vec::new, |before| before.additional_traits(path));
        let current = now.additional_traits(path);
        found
            .additional_traits
            .extend(earlier.iter().chain(&current).map(|(path, _)| path.clone()));
        let old = before.map_or_else(BTreeSet::new, |rows| rows.pointers(path));
        let new = now.pointers(path);
        for key in old.symmetric_difference(&new) {
            found.pointer_traits.insert(key.clone());
            let rows = self.landings_mut();
            let bytes = size_of::<PathKey>().saturating_add(key.bytes());
            if new.contains(key) {
                rows.pointer_traits.insert(key.clone(), ());
                rows.bytes = rows.bytes.saturating_add(bytes);
            } else {
                rows.pointer_traits.remove(key);
                rows.bytes = rows.bytes.saturating_sub(bytes);
            }
        }
        self.landings_mut()
            .replace_additional_traits(&earlier, &current);
    }

    fn landings_mut(&mut self) -> &mut Landings {
        Arc::make_mut(&mut self.landings)
    }

    /// Lets the members stated at `from` come to where they belong `now`, and adds the path
    /// with the places before and after to `reached`.
    fn relocate(
        &mut self,
        from: &PathKey,
        (before, now): (Belonging<'_>, Belonging<'_>),
        reached: &mut BTreeSet<PathKey>,
    ) {
        let (before, now) = (before.ends(from), now.ends(from));
        self.landings_mut().relocate(from, &before, &now);
        reached.insert(from.clone());
        reached.extend(before);
        reached.extend(now);
    }

    /// Looks up the types behind the associated types that implementations of the files in
    /// `found` are written for, and behind those that differ. Lists the latter in `found`,
    /// and gives the paths that lead to another type now.
    fn place_associated(
        &mut self,
        earlier: Option<EarlierMembers<'_>>,
        found: &mut Reached,
    ) -> BTreeSet<PathKey> {
        let types = Arc::clone(&self.types);
        let named = |implemented: &Implemented| match implemented {
            Implemented::Member(path) => Some(path.clone()),
            Implemented::Type(_) | Implemented::Unknown => None,
        };
        let mut asked = BTreeSet::new();
        if let Some(earlier) = earlier {
            let owners = found.files.iter();
            let owners = owners.filter_map(|path| types.owners(path.as_str()));
            asked.extend(owners.flat_map(FileOwners::every).filter_map(named));
            found.associated = self.differing_associated(earlier, &found.members);
            asked.extend(found.associated.iter().cloned());
        } else {
            let owners = types.every_owner().map(|(_, owners)| owners);
            asked.extend(owners.flat_map(FileOwners::every).filter_map(named));
        }
        let mut differing = BTreeSet::new();
        for path in asked {
            let target = self.associated_type_at(&path);
            let owner = target.and_then(|target| self.key_path(target));
            let owner = owner.map(|owner| PathKey::new(&owner));
            if self.landings.associated.get(&path) == owner.as_ref() {
                continue;
            }
            let associated = &mut self.landings_mut().associated;
            match owner {
                Some(owner) => associated.insert(path.clone(), owner),
                None => associated.remove(&path),
            };
            differing.insert(path);
        }
        differing
    }

    /// The paths of `members` with another associated type than before, and those of an
    /// associated type where an item appeared or left.
    fn differing_associated(
        &self,
        earlier: EarlierMembers<'_>,
        members: &BTreeSet<PathKey>,
    ) -> BTreeSet<PathKey> {
        let mut differing = BTreeSet::new();
        for path in members {
            let before = self.earlier_associated(earlier, path);
            if before != self.present_associated(path).map(Some) {
                differing.insert(path.clone());
            }
        }
        for (key, row) in self.changed_rows.of(TableName::Types) {
            let Key::Path(path) = key else {
                continue;
            };
            let path = PathKey::new(path);
            if row.changes_presence()
                && (self.present_associated(&path).is_some()
                    || self.earlier_associated(earlier, &path).is_some())
            {
                differing.insert(path);
            }
        }
        differing
    }

    fn present_associated(&self, path: &PathKey) -> Option<AssociatedCell> {
        let Found::One(by) = self.member_rows().own_member(path) else {
            return None;
        };
        let target = self.bind_member(by)?;
        let is_type = target.symbol.kinds.contains(&SymbolKind::Type);
        is_type.then(|| {
            let file = target.file;
            let cell = declared_cell(file.path.as_str(), file.placement, target.symbol);
            (cell, self.left_open(target))
        })
    }

    /// The associated type that was at `path`; `Some(None)` for a member of which nothing is
    /// known any more.
    #[allow(clippy::option_option)]
    fn earlier_associated(
        &self,
        EarlierMembers { rows, touched }: EarlierMembers<'_>,
        path: &PathKey,
    ) -> Option<Option<AssociatedCell>> {
        let Found::One(MemberBy::Stated(by)) = rows.own_member(path) else {
            return None;
        };
        let stated = rows.stated;
        let at = (&by.path, None, by.ordinal());
        let found = stated.earlier_at(at, (touched, self.sources()), |path, placement, symbol| {
            let is_type = symbol.kinds.contains(&SymbolKind::Type);
            is_type.then(|| {
                let open = stated.leaves_open(path, &symbol.item_range);
                (declared_cell(path, placement, symbol), open)
            })
        });
        match found {
            Some(None) => None,
            Some(Some(cell)) => Some(Some(cell)),
            None => Some(None),
        }
    }
}
