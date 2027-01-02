//! The types the Rust files name, kept by file.
//!
//! An implementation, a field, a type alias and the signature of a callable name a type, and
//! finding that type takes most of the time these tables need. So each file has a step of
//! its own ([`super::file_steps`]), which finds the types the file names.
//!
//! The steps read only tables that are finished before them. A path that names no item can
//! still name an associated type, and the members are not there yet: the step holds such a
//! path, and a lookup that comes to it reads the member there ([`super::member_rows`]). No
//! table is put together from the results: each lookup reads the result of one file.

use std::collections::BTreeSet;
use std::sync::Arc;

use get_size2::GetSizeTracker;
use rift_core::ProjectPath;
use rift_protocol::retained_arc_material;
use rift_syntax::{RustSymbolKind, StaticInherentImpl};

use super::super::replay::askers::Form;
use super::edited_bodies::EditedBodies;
use super::file_steps::FileSteps;
use super::returns::{Opening, PlacedMethod, PlacedTypes, ReadRows, context_rows};
use super::sorted_map::SortedMap;
use super::stated_rows::{Contributor, PathKey, Sources, always_listed};
use super::trait_implementations::Kept;
use super::{
    FieldType, File, NamedType, Namespaces, PriorTables, ReadCrate, TableName, Target, Work,
    inherent_member,
};

/// A type by its place among the declarations of its file. It holds until that file differs
/// by more than the text of a function body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TypePlace {
    pub(super) file: ProjectPath,
    /// The position among the other placements of the file; `None` for its own one.
    pub(super) placement: Option<usize>,
    pub(super) ordinal: usize,
    /// The crate the type resolves in, when it leaves the crate that reads it.
    ended: Option<EndedIn>,
}

/// One crate among those that compile a file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EndedIn {
    /// `None` for the file of the type.
    file: Option<ProjectPath>,
    context: Option<usize>,
}

impl TypePlace {
    pub(super) fn capture(
        (target, ended): (Target<'_>, Option<ReadCrate<'_>>),
        sources: Sources<'_, '_>,
    ) -> Option<Self> {
        let path = target.file.path;
        let ended = match ended {
            None => None,
            Some(ended) => Some(EndedIn {
                file: if ended.path == path.as_str() {
                    None
                } else {
                    Some(sources.files.get(ended.path)?.document.path.clone())
                },
                context: ended.context,
            }),
        };
        Some(Self {
            file: path.clone(),
            placement: sources.placement(target.file)?,
            ordinal: target.file.facts.symbols().element_offset(target.symbol)?,
            ended,
        })
    }

    pub(super) fn bind<'source>(
        &self,
        sources: Sources<'_, 'source>,
    ) -> Option<FieldType<'source>> {
        let file = sources.source(self.file.as_str(), self.placement)?;
        let symbol = file.facts.symbols().get(self.ordinal)?;
        let ended = match &self.ended {
            None => None,
            Some(ended) => Some(ReadCrate {
                path: match &ended.file {
                    None => file.path.as_str(),
                    Some(path) => sources.files.get(path.as_str())?.document.path.as_str(),
                },
                context: ended.context,
            }),
        };
        Some(FieldType {
            owner: Target { file, symbol },
            ended,
        })
    }

    /// The path and the position of the crate the type resolves in, when it leaves the crate
    /// that reads it.
    pub(super) fn ended(&self) -> Option<(&str, Option<usize>)> {
        let ended = self.ended.as_ref()?;
        let path = ended.file.as_ref().unwrap_or(&self.file);
        Some((path.as_str(), ended.context))
    }

    fn bytes(&self) -> usize {
        let ended = self.ended.as_ref().and_then(|ended| ended.file.as_ref());
        let ended = ended.map_or(0, |path| path.as_str().len());
        self.file.as_str().len().saturating_add(ended)
    }
}

/// The type a field or the signature of a callable names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TypeOwner {
    Declared(TypePlace),
    /// No item has this path. An associated type can.
    Member(PathKey),
    /// The associated type at this path, or else the trait around the callable that
    /// returns `Self`.
    MemberOr(Box<(PathKey, TypePlace)>),
    /// A type without a place to hold it by. The step runs in every publication, and the
    /// lookups count as answered differently in each.
    Unplaced,
}

impl TypeOwner {
    /// Holds what `named`, written in `file`, stands for.
    pub(super) fn capture(named: NamedType<'_>, file: &File<'_>, sources: Sources<'_, '_>) -> Self {
        match named {
            NamedType::Item(owner, ended) => {
                let ended = (ended != ReadCrate::reader(file)).then_some(ended);
                let place = TypePlace::capture((owner, ended), sources);
                debug_assert!(place.is_some(), "a type of this publication");
                place.map_or(Self::Unplaced, Self::Declared)
            }
            NamedType::Member(path) => Self::Member(PathKey::new(&path)),
        }
    }

    pub(super) fn place(&self) -> Option<&TypePlace> {
        match self {
            Self::Declared(place) => Some(place),
            Self::MemberOr(either) => Some(&either.1),
            Self::Member(_) | Self::Unplaced => None,
        }
    }

    /// The path where an associated type can decide what this stands for.
    pub(super) fn member(&self) -> Option<&PathKey> {
        match self {
            Self::Member(path) => Some(path),
            Self::MemberOr(either) => Some(&either.0),
            Self::Declared(_) | Self::Unplaced => None,
        }
    }

    fn place_mut(&mut self) -> Option<&mut TypePlace> {
        match self {
            Self::Declared(place) => Some(place),
            Self::MemberOr(either) => Some(&mut either.1),
            Self::Member(_) | Self::Unplaced => None,
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Declared(place) => place.bytes(),
            Self::Member(path) => path.bytes(),
            Self::Unplaced => 0,
            Self::MemberOr(either) => size_of::<(PathKey, TypePlace)>()
                .saturating_add(either.0.bytes())
                .saturating_add(either.1.bytes()),
        }
    }
}

/// A type has no place, or its place holds no declaration any more.
pub(super) struct Gone;

/// The type an implementation is written for.
#[derive(Clone, Debug)]
pub(super) enum Implemented {
    Unknown,
    /// The path of the type under the crate key of its file.
    Type(PathKey),
    /// No item has this path. An associated type can.
    Member(PathKey),
}

impl Implemented {
    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Unknown => 0,
            Self::Type(path) | Self::Member(path) => path.bytes(),
        }
    }
}

/// The types the implementations of one file are written for, at each of its placements.
#[derive(Clone, Debug, Default)]
pub(super) struct FileOwners {
    /// By the place among the implementations of the file; only one with members is read.
    implementations: Box<[Implemented]>,
    pub(super) provided: Box<[Kept]>,
    /// Each member of an implementation with the place of that one, in order.
    members: Box<[(usize, usize)]>,
    /// The methods at each other placement of the file, in the order of these.
    pub(super) placed: Box<[Box<[PlacedMethod]>]>,
}

impl FileOwners {
    /// The type of the implementation that the declaration at `ordinal` is a member of.
    pub(super) fn implemented(&self, ordinal: usize) -> Option<&Implemented> {
        let at = self.members.binary_search_by_key(&ordinal, |row| row.0);
        self.implementations.get(self.members[at.ok()?].1)
    }

    /// Every type with an implementation here.
    pub(super) fn every(&self) -> impl Iterator<Item = &Implemented> {
        let placed = self.placed.iter().flat_map(|methods| methods.iter());
        let placed = placed.map(|method| &method.implemented);
        self.implementations
            .iter()
            .chain(placed)
            .chain(self.provided.iter().map(|kept| &kept.owner))
    }

    fn heap_bytes(&self) -> usize {
        let implementations = self
            .implementations
            .iter()
            .map(|implemented| size_of::<Implemented>().saturating_add(implemented.heap_bytes()));
        let placed = self.placed.iter().map(|methods| {
            let methods = methods.iter().map(PlacedMethod::bytes);
            methods.fold(size_of::<Box<[PlacedMethod]>>(), usize::saturating_add)
        });
        let provided = self.provided.iter().map(|kept| {
            size_of::<Kept>()
                .saturating_add(kept.owner.heap_bytes())
                .saturating_add(
                    kept.implementation
                        .bytes()
                        .saturating_sub(size_of::<super::trait_implementations::Implementation>()),
                )
        });
        implementations
            .chain(placed)
            .chain(provided)
            .fold(size_of_val(self.members.as_ref()), usize::saturating_add)
    }
}

/// The types the fields and callables of one file name, by the places of its declarations.
#[derive(Clone, Debug, Default)]
pub(super) struct TypeRows {
    /// Applicable traits of implementations for types outside the project.
    pub(super) iterator_traits: Box<[TypePlace]>,
    /// The fields and callables, read in the own crate of the file.
    pub(super) own: ReadRows,
    /// The same in each other crate that compiles the file, by its position among the crate
    /// contexts.
    pub(super) contexts: Box<[ReadRows]>,
    /// The callables at each other placement of the file, in the order of these. The fields
    /// are left out: no lookup asks for their types at another placement.
    pub(super) placed: Box<[ReadRows]>,
    /// The work of the step.
    used: usize,
}

/// What the step of one file finds.
struct Named {
    owners: FileOwners,
    rows: TypeRows,
}

impl Named {
    /// What `file` names, at each of its placements and in each crate that compiles it.
    fn of<'source>(
        namespaces: &Namespaces<'source>,
        file: &File<'source>,
        opening: &Opening<'_, 'source>,
    ) -> Self {
        let mut work = Work::new();
        let written = file.facts.inherent_impls();
        let mut members = Vec::new();
        for (ordinal, symbol) in file.document.facts.symbols().iter().enumerate() {
            if symbol.container.is_none() || symbol.is_rust_local_binding() {
                continue;
            }
            if let Some(implementation) = inherent_member(file, symbol) {
                let place = written.element_offset(implementation);
                members.extend(place.map(|place| (ordinal, place)));
            }
        }
        let mut implementations = vec![Implemented::Unknown; written.len()];
        let places = members.iter().map(|(_, place)| *place);
        for place in places.collect::<BTreeSet<_>>() {
            implementations[place] = namespaces.implemented_type(file, &written[place], &mut work);
        }
        let mut iterator_traits = Vec::new();
        for implementation in written {
            if file.conditional(implementation.type_path)
                || namespaces
                    .type_behind((file, implementation.type_path), &mut work)
                    .and_then(|behind| behind.named)
                    .is_some()
            {
                continue;
            }
            for edge in file.heritage_from(implementation.type_path) {
                if let Some(target) = namespaces
                    .edge_type_target(file, edge.target, &mut work)
                    .filter(|target| RustSymbolKind::Trait.matches(target.symbol.kind))
                    && let Some(place) = TypePlace::capture((target, None), namespaces.sources())
                {
                    iterator_traits.push(place);
                }
            }
        }
        let own = ReadRows::of(namespaces, file, &mut work);
        let contexts = context_rows(namespaces, file, opening, &mut work);
        let others = namespaces.placed.get(file.document.path.as_str());
        let others = others.into_iter().flatten().copied();
        let rows = others.map(|document| {
            let PlacedTypes { methods, read } =
                PlacedTypes::of(namespaces, document, opening, &mut work);
            (methods, read)
        });
        let (methods, read) = rows.unzip::<_, _, Vec<_>, Vec<_>>();
        Self {
            owners: FileOwners {
                implementations: implementations.into(),
                provided: namespaces.retained_implementations(file, &mut work).into(),
                members: members.into(),
                placed: methods.into(),
            },
            rows: TypeRows {
                iterator_traits: iterator_traits.into(),
                own,
                contexts,
                placed: read.into(),
                used: work.used,
            },
        }
    }
}

impl TypeRows {
    /// The type of the field `by` states, read at the placement that states it.
    pub(super) fn stated_field(&self, by: &Contributor) -> Option<&TypeOwner> {
        let read = match by.field_placement() {
            Some(other) => self.placed.get(other)?,
            None => &self.own,
        };
        read.field(by.ordinal())
    }

    /// Every type with the place of the declaration that names it, list after list.
    #[cfg(test)]
    pub(super) fn lists(&self) -> impl Iterator<Item = &(usize, TypeOwner)> {
        let read = std::iter::once(&self.own).chain(&self.contexts);
        read.chain(&self.placed).flat_map(ReadRows::lists)
    }

    /// What the fields and callables name, in every crate and at every placement.
    pub(super) fn owners(&self) -> impl Iterator<Item = &TypeOwner> {
        let read = std::iter::once(&self.own).chain(&self.contexts);
        read.chain(&self.placed).flat_map(ReadRows::owners)
    }

    /// Whether an edit of one of `bodies` moved a declaration these rows name.
    fn has_moved(&self, bodies: &EditedBodies) -> bool {
        self.owners()
            .filter_map(TypeOwner::place)
            .chain(self.iterator_traits.iter())
            .any(|place| bodies.place(place.file.as_str(), place.ordinal) != Some(place.ordinal))
    }

    /// These rows with the present places of the declarations; `None` when one is gone.
    fn moved(&self, bodies: &EditedBodies) -> Option<Self> {
        let mut rows = self.clone();
        let read = std::iter::once(&mut rows.own).chain(&mut rows.contexts);
        let read = read.chain(&mut rows.placed);
        for owner in read.flat_map(ReadRows::owners_mut) {
            if let Some(place) = owner.place_mut() {
                place.ordinal = bodies.place(place.file.as_str(), place.ordinal)?;
            }
        }
        for place in &mut rows.iterator_traits {
            place.ordinal = bodies.place(place.file.as_str(), place.ordinal)?;
        }
        Some(rows)
    }

    fn heap_bytes(&self) -> usize {
        let others = self.contexts.iter().chain(&self.placed);
        others
            .map(ReadRows::heap_bytes)
            .fold(self.own.heap_bytes(), usize::saturating_add)
            .saturating_add(size_of_val(self.contexts.as_ref()))
            .saturating_add(size_of_val(self.placed.as_ref()))
            .saturating_add(size_of_val(self.iterator_traits.as_ref()))
            .saturating_add(
                self.iterator_traits
                    .iter()
                    .map(TypePlace::bytes)
                    .sum::<usize>(),
            )
    }
}

/// The tables the steps read: those the files state, with the aliases, the imports and what
/// follows from the crates.
fn read_forms() -> BTreeSet<Form> {
    let finished = [
        TableName::Types,
        TableName::Values,
        TableName::Imports,
        TableName::CrateRoots,
        TableName::CrateKeys,
        TableName::LinkingCrates,
        TableName::CrateDependencies,
    ];
    let mut forms = always_listed();
    forms.extend(finished.map(Form::from));
    forms
}

/// What every file names, with what the steps asked. One publication hands it to the next.
#[derive(Clone, Debug, Default)]
pub(in crate::static_resolution) struct FileTypes {
    files: SortedMap<ProjectPath, Arc<TypeRows>>,
    /// The types of the implementations. They are held for every file: without them it is not
    /// known where the members of a file lay.
    owners: SortedMap<ProjectPath, Arc<FileOwners>>,
    steps: FileSteps,
    /// The work of all steps, those of earlier publications included.
    used: usize,
    bytes: usize,
}

/// The steps an edit concerns.
struct Concerned {
    /// The files whose steps run again.
    due: Vec<ProjectPath>,
    /// The files that are no Rust files any more.
    gone: Vec<ProjectPath>,
    /// The other files that name a declaration with another place now.
    moved: Vec<(ProjectPath, TypeRows)>,
}

/// The types the files of a publication name.
pub(super) struct PreparedTypes {
    pub(super) types: Arc<FileTypes>,
    /// How many steps ran.
    pub(super) ran: usize,
    /// The files whose types can differ from the earlier ones, those that are gone included.
    pub(super) reached: BTreeSet<ProjectPath>,
}

impl FileTypes {
    /// The types the files of `namespaces` name: those of the earlier publication, where
    /// there are some, but for the files an edit concerns.
    /// With `capture` the steps list what they read, for the next publication.
    pub(super) fn prepare<'source>(
        namespaces: &Namespaces<'source>,
        tables: &PriorTables<'_>,
        opening: &Opening<'_, 'source>,
        steps: (bool, bool),
    ) -> PreparedTypes {
        let listed = read_forms();
        let changed = &namespaces.changed_rows;
        let is_comparable = listed.iter().all(|form| changed.covers(*form));
        let held = tables.member_types.filter(|_| is_comparable);
        let mut reached = BTreeSet::new();
        let (mut types, due) = if let Some(held) = held {
            let concerned = held.concerned(namespaces, tables);
            let Concerned { due, gone, moved } = concerned;
            if due.is_empty() && gone.is_empty() && moved.is_empty() {
                return PreparedTypes {
                    types: Arc::clone(held),
                    ran: 0,
                    reached,
                };
            }
            let mut types = Self::clone(held);
            for path in gone {
                types.set(&path, None);
                types.set_owners(&path, None);
                types.steps.remove(&path);
                reached.insert(path);
            }
            for (path, rows) in moved {
                types.set(&path, Some(rows));
                reached.insert(path);
            }
            (types, due)
        } else {
            let earlier = tables.member_types.into_iter();
            let earlier = earlier.flat_map(|types| types.every_owner());
            reached.extend(earlier.map(|(path, _)| path.clone()));
            (Self::default(), namespaces.rust_paths())
        };
        types.run(namespaces, &due, opening, (&listed, steps));
        let ran = due.len();
        reached.extend(due);
        PreparedTypes {
            types: Arc::new(types),
            ran,
            reached,
        }
    }

    /// The steps that can find something else: the files of `changed` and those with other
    /// crate keys, the files that read one of these or a changed row, those with an edited
    /// body, and those whose step has no list.
    fn concerned(
        &self,
        namespaces: &Namespaces<'_>,
        PriorTables {
            changed, bodies, ..
        }: &PriorTables<'_>,
    ) -> Concerned {
        let changed = namespaces.touched_files(changed);
        let mut due = self.steps.concerned(changed, &namespaces.changed_rows);
        due.extend(bodies.paths().cloned());
        let mut moved = Vec::new();
        let paths = bodies.paths().map(ProjectPath::as_str);
        for path in self.steps.readers(paths) {
            if due.contains(&path) {
                continue;
            }
            let Some(rows) = self.files.get(path.as_str()) else {
                due.insert(path);
                continue;
            };
            if rows.has_moved(bodies) {
                match rows.moved(bodies) {
                    Some(rows) => moved.push((path, rows)),
                    None => {
                        due.insert(path);
                    }
                }
            }
        }
        let due = due.into_iter();
        let (due, gone) = due.partition(|path| namespaces.is_rust_file(path));
        Concerned { due, gone, moved }
    }

    /// Runs the steps of the files of `due`, and takes over what they asked about the tables
    /// whose changed rows are `listed`.
    fn run<'source>(
        &mut self,
        namespaces: &Namespaces<'source>,
        due: &[ProjectPath],
        opening: &Opening<'_, 'source>,
        (listed, steps): (&BTreeSet<Form>, (bool, bool)),
    ) {
        let results = self.steps.run(due, steps, |path| {
            let file = namespaces.source_files.0.get(path)?;
            Some(Named::of(namespaces, file, opening))
        });
        for (path, (named, questions)) in due.iter().zip(results) {
            let Some(Named { owners, rows }) = named else {
                continue;
            };
            self.set_owners(path, Some(owners));
            let is_partial = rows
                .owners()
                .any(|owner| matches!(owner, TypeOwner::Unplaced));
            self.set(path, Some(rows));
            let questions = questions.filter(|_| !is_partial);
            self.steps.register(path, questions, listed);
        }
    }

    /// Sets or takes out what the file at `path` names.
    fn set(&mut self, path: &ProjectPath, rows: Option<TypeRows>) {
        let charge = |rows: &TypeRows| (Self::bytes_of(path, rows), rows.used);
        let (bytes, used) = rows.as_ref().map_or((0, 0), charge);
        let held = match rows {
            Some(rows) => self.files.insert(path.clone(), Arc::new(rows)),
            None => self.files.remove(path),
        };
        let before = held.map_or((0, 0), |held| charge(&held));
        self.bytes = self.bytes.saturating_sub(before.0).saturating_add(bytes);
        self.used = self.used.saturating_sub(before.1).saturating_add(used);
    }

    /// Sets or takes out the types the implementations of the file at `path` are written for.
    fn set_owners(&mut self, path: &ProjectPath, owners: Option<FileOwners>) {
        let charge = |owners: &FileOwners| {
            size_of::<(ProjectPath, Arc<FileOwners>)>()
                .saturating_add(size_of::<FileOwners>())
                .saturating_add(path.as_str().len())
                .saturating_add(owners.heap_bytes())
        };
        let bytes = owners.as_ref().map_or(0, charge);
        let held = match owners {
            Some(owners) => self.owners.insert(path.clone(), Arc::new(owners)),
            None => self.owners.remove(path),
        };
        let before = held.map_or(0, |held| charge(&held));
        self.bytes = self.bytes.saturating_sub(before).saturating_add(bytes);
    }

    /// The bytes of what the file at `path` names, with its place in the map.
    fn bytes_of(path: &ProjectPath, rows: &TypeRows) -> usize {
        size_of::<(ProjectPath, Arc<TypeRows>)>()
            .saturating_add(size_of::<TypeRows>())
            .saturating_add(path.as_str().len())
            .saturating_add(rows.heap_bytes())
    }

    /// These results in at most `room` bytes, the types of the implementations aside. What
    /// the steps asked goes first, for those that take the least work for the bytes they
    /// hold: such a step runs in every publication, and its result still tells what differs.
    /// Only when all these lists are gone are the results themselves left out.
    ///
    /// This walks every file, but only in a publication whose results do not fit.
    pub(in crate::static_resolution) fn within(self: &Arc<Self>, room: usize) -> Arc<Self> {
        if self.bytes() <= room {
            return Arc::clone(self);
        }
        let mut files = Vec::new();
        for (path, rows) in self.files.iter() {
            let asked = self.steps.list_bytes(path);
            let bytes = Self::bytes_of(path, rows).saturating_add(asked);
            let used = if self.steps.is_unlisted(path) {
                0
            } else {
                rows.used
            };
            files.push((used as u128, bytes as u128, path));
        }
        files.sort_by(|(used, bytes, _), (other_used, other_bytes, _)| {
            (used * other_bytes).cmp(&(other_used * bytes))
        });
        let mut kept = Self::clone(self);
        for (_, _, path) in &files {
            if kept.bytes() <= room {
                return Arc::new(kept);
            }
            kept.steps.run_always(path);
        }
        for (_, _, path) in &files {
            if kept.bytes() <= room {
                break;
            }
            kept.set(path, None);
        }
        Arc::new(kept)
    }

    /// How many files have a held result that stands until an edit concerns it, and how many
    /// have a step that runs in every publication.
    pub(in crate::static_resolution) fn counts(&self) -> (usize, usize) {
        let held = self.files.iter();
        let held = held.filter(|(path, _)| !self.steps.is_unlisted(path));
        (held.count(), self.steps.unlisted())
    }

    /// What the file at `path` names.
    pub(super) fn rows(&self, path: &str) -> Option<&TypeRows> {
        self.files.get(path).map(Arc::as_ref)
    }

    /// The files whose fields or callables name a member of `paths`. This walks every file, but
    /// only after an edit of an associated type.
    pub(super) fn files_with_member(&self, paths: &BTreeSet<PathKey>) -> Vec<&ProjectPath> {
        let names = |rows: &TypeRows| {
            let mut members = rows.owners().filter_map(TypeOwner::member);
            members.any(|member| paths.contains(member))
        };
        let files = self.files.iter();
        let files = files.filter(|(_, rows)| names(rows));
        files.map(|(path, _)| path).collect()
    }

    /// The types the implementations of the file at `path` are written for.
    pub(super) fn owners(&self, path: &str) -> Option<&FileOwners> {
        self.owners.get(path).map(Arc::as_ref)
    }

    /// The types the implementations of every file are written for.
    pub(super) fn every_owner(&self) -> impl Iterator<Item = (&ProjectPath, &FileOwners)> {
        let files = self.owners.iter();
        files.map(|(path, owners)| (path, owners.as_ref()))
    }

    /// The work of all steps.
    pub(super) const fn used(&self) -> usize {
        self.used
    }

    /// The bytes a publication is charged for the rows, for what the steps asked and for the
    /// names of the files without a list.
    pub(in crate::static_resolution) const fn bytes(&self) -> usize {
        self.bytes.saturating_add(self.steps.bytes())
    }

    pub(in crate::static_resolution) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
    ) -> (usize, T) {
        let (files, tracker) = self.files.retained_size(tracker, |_, rows, tracker| {
            retained_arc_material(rows, tracker, |rows, tracker| (rows.heap_bytes(), tracker))
        });
        let (owners, tracker) = self.owners.retained_size(tracker, |_, owners, tracker| {
            retained_arc_material(owners, tracker, |owners, tracker| {
                (owners.heap_bytes(), tracker)
            })
        });
        let bytes = files.saturating_add(owners);
        (bytes.saturating_add(self.steps.bytes()), tracker)
    }
}

impl<'source> Namespaces<'source> {
    /// The type `implementation` of `file` is written for.
    pub(super) fn implemented_type(
        &self,
        file: &File<'source>,
        implementation: &StaticInherentImpl,
        work: &mut Work,
    ) -> Implemented {
        match self.named_type(file, implementation.type_path, work) {
            Some(NamedType::Item(owner, _)) => self
                .reader_path(file, implementation.type_path.start, owner)
                .map_or(Implemented::Unknown, |path| {
                    Implemented::Type(PathKey::new(&path))
                }),
            Some(NamedType::Member(path)) => Implemented::Member(PathKey::new(&path)),
            None => Implemented::Unknown,
        }
    }

    /// The type `owner` stands for in this publication.
    pub(super) fn bind_owner(&self, owner: &TypeOwner) -> Result<Option<FieldType<'source>>, Gone> {
        let member = |path: &PathKey| {
            let owner = self.associated_type_at(path);
            owner.map(|owner| FieldType { owner, ended: None })
        };
        let bound = |place: &TypePlace| {
            let bound = place.bind(self.sources());
            debug_assert!(bound.is_some(), "{place:?} holds no declaration");
            bound.map(Some).ok_or(Gone)
        };
        match owner {
            TypeOwner::Declared(place) => bound(place),
            TypeOwner::Member(path) => Ok(member(path)),
            TypeOwner::Unplaced => Err(Gone),
            TypeOwner::MemberOr(either) => match member(&either.0) {
                Some(member) => Ok(Some(member)),
                None => bound(&either.1),
            },
        }
    }
}
