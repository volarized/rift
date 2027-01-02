//! The names that exports give Rust declarations of other modules, and the types and values
//! as every later stage reads them: the rows the files state together with these names.
//!
//! An alias names its target by the address of a declaration. Which declaration that is
//! follows from the files with that identity path, so an update looks again for the
//! aliases of the files that differ and for those onto such a file, and leaves the others.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use get_size2::GetSizeTracker;
use rift_core::ProjectPath;
use rift_protocol::read::SymbolKind;
use rift_protocol::retained_arc_material;
use rift_syntax::{PlacedAlias, RustSymbolKind, ShippedLanguage, SyntaxSymbol};

use super::sorted_map::SortedMap;
use super::stated_rows::{
    Contributor, Contributors, PathKey, Sources, Stated, StatedRows, address, owned_key,
    stated_form,
};
use super::{File, Namespaces, Work};
use crate::static_resolution::replay::askers::{Form, Stage};
use crate::static_resolution::replay::changed_rows::ChangedRows;
use crate::static_resolution::replay::lookups::{
    Cell, Key, TableName, record_below, record_presence, record_row,
};

/// The tables an alias adds to.
const ALIASED: [TableName; 2] = [TableName::Types, TableName::Values];

/// A table and a key of it.
type Place = (TableName, PathKey);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Alias {
    key: PathKey,
    /// The identity path of the file and the qualified name there that the alias names.
    path: Arc<str>,
    name: Box<str>,
    declaration_ordinal: usize,
    /// The table of the declaration and the declaration; `None` where none or several
    /// have the name.
    onto: Option<(TableName, Contributor)>,
}

impl Alias {
    /// The alias before its declaration is looked for; `None` for a target that is no
    /// Rust declaration of the workspace.
    fn unresolved(placed: &PlacedAlias) -> Option<Self> {
        let (path, name, declaration_ordinal) = rust_declaration(&placed.target_identity)?;
        Some(Self {
            key: PathKey::new(&placed.identity.qualified_path()),
            path: path.into(),
            name: name.into(),
            declaration_ordinal,
            onto: None,
        })
    }

    fn place(&self) -> Option<Place> {
        let (table, _) = self.onto.as_ref()?;
        Some((*table, self.key.clone()))
    }

    /// The bytes the alias takes, with its place in the tables.
    fn bytes(&self) -> usize {
        self.key
            .bytes()
            .saturating_add(self.path.len())
            .saturating_add(self.name.len())
            .saturating_add(size_of::<Self>())
            .saturating_add(size_of::<Claim>())
            .saturating_add(size_of::<(PathKey, Arc<[Claim]>)>())
    }
}

/// One alias at a key: the file with the alias, its place there, and the declaration.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Claim {
    by: ProjectPath,
    at: usize,
    onto: Contributor,
}

/// The aliases of every file, by file and by key.
#[derive(Clone, Debug, Default, PartialEq)]
pub(in crate::static_resolution) struct AliasRows {
    /// Only files with aliases of Rust declarations.
    files: SortedMap<ProjectPath, Arc<[Alias]>>,
    /// By the identity path they name, the files with these aliases.
    naming: SortedMap<Arc<str>, Arc<[ProjectPath]>>,
    /// The identity path of each Rust file where it is not the path of the file.
    identities: SortedMap<ProjectPath, Arc<str>>,
    /// Only tables with rows.
    tables: BTreeMap<TableName, SortedMap<PathKey, Arc<[Claim]>>>,
    used: usize,
    bytes: usize,
}

/// What the files with one identity path declare under a name an alias gives.
enum Found {
    Nothing,
    One(TableName, Contributor),
    Several,
}

/// An address counts declarations with the same name, including implementations.
/// Group by ordinal first so all first declarations share one name table per file.
type Wanted = BTreeMap<Arc<str>, BTreeMap<usize, BTreeMap<Box<str>, Found>>>;

/// The path, name and ordinal written by `rift_core::declaration_address`.
fn rust_declaration(address: &str) -> Option<(String, String, usize)> {
    let declared = address
        .strip_prefix(rift_core::constants::DECLARATION_ADDRESS_PREFIX)?
        .strip_prefix(ShippedLanguage::Rust.name())?
        .strip_prefix('/')?;
    let (path, name) = declared.rsplit_once('/')?;
    // Only the address of a later declaration holds an ordinal; a name escapes the mark.
    let (name, ordinal) = match name.split_once('#') {
        Some((base, suffix)) => (base, suffix.parse::<std::num::NonZeroUsize>().ok()?.get()),
        None => (name, 0),
    };
    let decoded = |text| {
        let text = percent_encoding::percent_decode_str(text).decode_utf8();
        text.ok().map(std::borrow::Cow::into_owned)
    };
    Some((decoded(path)?, decoded(name)?, ordinal))
}

/// The table an alias of the declaration adds to.
fn table_of(symbol: &SyntaxSymbol) -> TableName {
    if symbol.kinds.contains(&SymbolKind::Type) || RustSymbolKind::Module.matches(symbol.kind) {
        TableName::Types
    } else {
        TableName::Values
    }
}

/// Looks for the wanted names among the declarations of `file`. Only a file some alias
/// names is gone through.
fn find_declarations<'source>(
    namespaces: &Namespaces<'source>,
    file: &File<'source>,
    wanted: &mut Wanted,
) {
    let document = file.document;
    let Some(ordinals) = wanted.get_mut(document.placement.identity_path()) else {
        return;
    };
    // Counted by the aliases, so that an update counts what a build from every file does.
    let mut work = Work::new();
    for (ordinal, symbol) in (0_u32..).zip(document.facts.symbols()) {
        let Some(found) = ordinals
            .get_mut(&symbol.declaration_ordinal)
            .and_then(|names| names.get_mut(symbol.qualified_name.as_str()))
        else {
            continue;
        };
        // A declaration in a module only an inactive or unknown configuration admits is
        // never an alias endpoint.
        if RustSymbolKind::Impl.matches(symbol.kind)
            || file.conditional(symbol.item_range)
            || namespaces
                .module_at(document.path.as_str(), symbol.item_range.start, &mut work)
                .is_none()
        {
            continue;
        }
        *found = match found {
            Found::Nothing => {
                let by = Contributor::declared(document.path.clone(), ordinal);
                Found::One(table_of(symbol), by)
            }
            Found::One(..) | Found::Several => Found::Several,
        };
    }
}

/// The Rust files of a publication.
fn rust_files<'files, 'source>(
    files: &'files BTreeMap<&'source str, File<'source>>,
) -> impl Iterator<Item = &'files File<'source>> {
    let files = files.values();
    files.filter(|file| file.language == Some(ShippedLanguage::Rust))
}

impl AliasRows {
    /// The aliases after those of the files of `touched`, and those onto one of these
    /// files, were read again; all of them with `every`. Without `previous`, `touched`
    /// names every file. Also gives the keys whose rows may differ.
    pub(super) fn updated<'source>(
        namespaces: &Namespaces<'source>,
        files: &BTreeMap<&'source str, File<'source>>,
        previous: Option<&Self>,
        touched: &BTreeSet<ProjectPath>,
        every: bool,
    ) -> (Self, BTreeSet<Place>) {
        let mut rows = previous.cloned().unwrap_or_default();
        let mut wanted = Wanted::new();
        let mut current = Vec::new();
        for path in rows.reached(files, touched, every) {
            let file = files
                .get(path.as_str())
                .filter(|file| file.language == Some(ShippedLanguage::Rust));
            let placed = file.map_or(&[][..], |file| file.document.placement.aliases());
            let aliases = placed
                .iter()
                .filter_map(Alias::unresolved)
                .collect::<Vec<_>>();
            for alias in &aliases {
                wanted
                    .entry(Arc::clone(&alias.path))
                    .or_default()
                    .entry(alias.declaration_ordinal)
                    .or_default()
                    .insert(alias.name.clone(), Found::Nothing);
            }
            current.push((path, aliases));
        }
        if !wanted.is_empty() {
            for file in rust_files(files) {
                find_declarations(namespaces, file, &mut wanted);
            }
        }
        for (_, aliases) in &mut current {
            for alias in aliases {
                let names = wanted
                    .get(&alias.path)
                    .and_then(|ordinals| ordinals.get(&alias.declaration_ordinal));
                if let Some(Found::One(table, by)) = names.and_then(|names| names.get(&alias.name))
                {
                    alias.onto = Some((*table, by.clone()));
                }
            }
        }
        let keys = rows.replace(current);
        (rows, keys)
    }

    /// The files whose aliases are read again. Takes over the identity paths of the
    /// touched files.
    fn reached(
        &mut self,
        files: &BTreeMap<&str, File<'_>>,
        touched: &BTreeSet<ProjectPath>,
        every: bool,
    ) -> BTreeSet<ProjectPath> {
        let mut reached = touched.clone();
        if every {
            reached.extend(self.files.iter().map(|(path, _)| path.clone()));
        }
        for path in touched {
            let identity = files
                .get(path.as_str())
                .filter(|file| file.language == Some(ShippedLanguage::Rust))
                .map(|file| file.document.placement.identity_path())
                .filter(|identity| *identity != path.as_str())
                .map(Arc::<str>::from);
            let earlier = match &identity {
                Some(identity) => self.identities.insert(path.clone(), Arc::clone(identity)),
                None => self.identities.remove(path),
            };
            let named = [identity.as_deref(), earlier.as_deref(), Some(path.as_str())];
            for identity in named.into_iter().flatten() {
                let naming = self.naming.get(identity);
                reached.extend(naming.into_iter().flat_map(|files| files.iter().cloned()));
            }
        }
        reached
    }

    /// Sets the aliases of each file, and gives the keys of all of these, earlier and now.
    fn replace(&mut self, current: Vec<(ProjectPath, Vec<Alias>)>) -> BTreeSet<Place> {
        let mut keys = BTreeSet::new();
        let mut replaced = BTreeSet::new();
        let mut claims = BTreeMap::<Place, Vec<Claim>>::new();
        let mut naming = BTreeMap::<Arc<str>, BTreeSet<ProjectPath>>::new();
        for (path, aliases) in current {
            let aliases = Arc::<[Alias]>::from(aliases);
            let earlier = if aliases.is_empty() {
                self.files.remove(&path)
            } else {
                self.files.insert(path.clone(), Arc::clone(&aliases))
            };
            let earlier = earlier.unwrap_or_default();
            keys.extend(
                earlier
                    .iter()
                    .chain(aliases.iter())
                    .filter_map(Alias::place),
            );
            if earlier == aliases {
                continue;
            }
            for alias in earlier.iter() {
                self.used = self.used.saturating_sub(1);
                self.bytes = self.bytes.saturating_sub(alias.bytes());
                naming.entry(Arc::clone(&alias.path)).or_default();
                if let Some(place) = alias.place() {
                    claims.entry(place).or_default();
                }
            }
            for (at, alias) in aliases.iter().enumerate() {
                self.used = self.used.saturating_add(1);
                self.bytes = self.bytes.saturating_add(alias.bytes());
                let files = naming.entry(Arc::clone(&alias.path)).or_default();
                files.insert(path.clone());
                if let (Some(place), Some((_, onto))) = (alias.place(), &alias.onto) {
                    claims.entry(place).or_default().push(Claim {
                        by: path.clone(),
                        at,
                        onto: onto.clone(),
                    });
                }
            }
            replaced.insert(path);
        }
        for (identity, mut files) in naming {
            let held = self.naming.get(&identity);
            let held = held.into_iter().flat_map(|files| files.iter());
            files.extend(held.filter(|path| !replaced.contains(*path)).cloned());
            if files.is_empty() {
                self.naming.remove(&identity);
            } else {
                self.naming.insert(identity, files.into_iter().collect());
            }
        }
        for ((table, key), mut claims) in claims {
            let rows = self.tables.entry(table).or_default();
            let held = rows.get(&key).into_iter().flat_map(|claims| claims.iter());
            claims.extend(held.filter(|claim| !replaced.contains(&claim.by)).cloned());
            claims.sort_unstable();
            if claims.is_empty() {
                rows.remove(&key);
            } else {
                rows.insert(key, claims.into());
            }
        }
        self.tables.retain(|_, rows| !rows.is_empty());
        keys
    }

    /// The work of reading every alias, the same for an update as for a build from every
    /// file.
    pub(super) const fn used(&self) -> usize {
        self.used
    }

    /// The bytes a publication is charged for the aliases.
    pub(in crate::static_resolution) const fn bytes(&self) -> usize {
        self.bytes
    }

    pub(in crate::static_resolution) fn retained_size<T: GetSizeTracker>(
        &self,
        tracker: T,
    ) -> (usize, T) {
        let (files, tracker) = self.files.retained_size(tracker, |_, aliases, tracker| {
            retained_arc_material(aliases, tracker, |aliases, tracker| {
                let text = aliases.iter().map(|alias| {
                    let names = alias.path.len().saturating_add(alias.name.len());
                    alias.key.bytes().saturating_add(names)
                });
                (text.fold(0, usize::saturating_add), tracker)
            })
        });
        let (naming, tracker) = self.naming.retained_size(tracker, |_, files, tracker| {
            retained_arc_material(files, tracker, |_, tracker| (0, tracker))
        });
        let (identities, tracker) = self
            .identities
            .retained_size(tracker, |_, identity, tracker| (identity.len(), tracker));
        let bytes = files.saturating_add(naming).saturating_add(identities);
        self.tables
            .values()
            .fold((bytes, tracker), |(bytes, tracker), rows| {
                let (held, tracker) = rows.retained_size(tracker, |_, claims, tracker| {
                    retained_arc_material(claims, tracker, |_, tracker| (0, tracker))
                });
                (bytes.saturating_add(held), tracker)
            })
    }

    fn claims(&self, table: TableName, path: &[String]) -> Option<&(PathKey, Arc<[Claim]>)> {
        self.tables.get(&table)?.find(PathKey::order(path))
    }

    fn below(&self, table: TableName, prefix: &[String]) -> bool {
        let rows = self.tables.get(&table);
        rows.and_then(|rows| rows.first_from(PathKey::order(prefix)))
            .is_some_and(|(key, _)| key.starts_with(prefix))
    }
}

/// What the files state at a key together with the aliases there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Finished<'rows> {
    Missing,
    /// Several declarations or aliases claim the key.
    Ambiguous,
    One(&'rows Contributor),
}

impl<'rows> Finished<'rows> {
    fn of(stated: Option<&'rows Contributors>, claims: &'rows [Claim]) -> Self {
        match (stated, claims) {
            (None, []) => Self::Missing,
            (None, [claim]) => Self::One(&claim.onto),
            (Some(stated), []) => stated.named().map_or(Self::Ambiguous, Self::One),
            _ => Self::Ambiguous,
        }
    }
}

/// The stated rows and the aliases of one publication.
#[derive(Clone, Copy)]
pub(super) struct Items<'rows> {
    pub(super) stated: &'rows StatedRows,
    pub(super) aliases: &'rows AliasRows,
}

impl Items<'_> {
    /// The finished row at a key written out with `declared`, as the stated rows write
    /// theirs.
    fn cells(
        self,
        (table, key): &Place,
        declared: impl Fn(&Contributor) -> Option<Cell>,
    ) -> Option<Box<[Cell]>> {
        let stated = self.stated.contributors_at(*table, key);
        let claims = self
            .aliases
            .tables
            .get(table)
            .and_then(|rows| rows.get(key));
        let claims = claims.map_or(&[][..], |claims| &claims[..]);
        let cells = match Finished::of(stated, claims) {
            Finished::Missing => return None,
            Finished::Ambiguous => Some(vec![Cell::Nothing]),
            Finished::One(by) => declared(by).map(|cell| vec![cell]),
        };
        Some(cells.unwrap_or_default().into_boxed_slice())
    }

    /// Adds the finished rows that differ from those of `previous` to the list, which
    /// names the differing stated rows already. `keys` are those whose aliases may differ.
    ///
    /// A finished row follows from the stated row and the aliases at its key, so it can
    /// differ only at a key where one of these does.
    pub(super) fn changed_since(
        self,
        previous: Self,
        mut keys: BTreeSet<Place>,
        (touched, sources): (&BTreeSet<ProjectPath>, Sources<'_, '_>),
        changed: &mut ChangedRows,
    ) {
        for table in ALIASED {
            let stated = changed.of(stated_form(table));
            keys.extend(stated.filter_map(|(key, _)| match key {
                Key::Path(path) => Some((table, PathKey::new(path))),
                _ => None,
            }));
        }
        for table in ALIASED {
            changed.cover(table);
        }
        for place in &keys {
            let (table, key) = place;
            let before = previous.cells(place, |by| {
                previous.stated.earlier(*table, by, (touched, sources))
            });
            let after = self.cells(place, |by| sources.cell(*table, by));
            changed.state_cells(*table, owned_key(*table, key), before, after);
        }
    }

    /// Fails unless `changed` lists exactly the finished rows that differ from `previous`.
    #[cfg(test)]
    pub(super) fn check_changes(
        self,
        previous: Self,
        (touched, sources): (&BTreeSet<ProjectPath>, Sources<'_, '_>),
        changed: &ChangedRows,
    ) {
        let mut keys = BTreeSet::new();
        for items in [previous, self] {
            for table in ALIASED {
                let stated = items.stated.keys(table).cloned();
                keys.extend(stated.map(|key| (table, key)));
                let aliases = items.aliases.tables.get(&table);
                let aliases = aliases.into_iter().flat_map(SortedMap::iter);
                keys.extend(aliases.map(|(key, _)| (table, key.clone())));
            }
        }
        let mut expected = ChangedRows::default();
        self.changed_since(previous, keys, (touched, sources), &mut expected);
        for table in ALIASED {
            assert!(changed.covers(table), "{table:?}");
            let rows = |changed: &ChangedRows| {
                let rows = changed.of(table).map(|(key, _)| key.clone());
                rows.collect::<Vec<_>>()
            };
            assert_eq!(
                rows(changed),
                rows(&expected),
                "the finished rows of {table:?} after a change of {touched:?}"
            );
        }
    }
}

/// The lookups in the types and values, recorded in the form the tables have at the stage.
impl<'source> Namespaces<'source> {
    fn item_form(&self, table: TableName) -> Form {
        Form {
            table,
            stage: self.item_stage,
        }
    }

    fn claims_at(&self, table: TableName, path: &[String]) -> Option<&(PathKey, Arc<[Claim]>)> {
        if self.item_stage != Stage::FINISHED {
            return None;
        }
        self.aliases.claims(table, path)
    }

    /// The type or value `table` names at `path`. Aliases count once they are placed.
    pub(super) fn item(&self, table: TableName, path: &[String]) -> Stated<'source> {
        let stated = self.stated.row(table, path);
        let claims = self.claims_at(table, path);
        let row = Finished::of(
            stated.map(|(_, by)| by),
            claims.map_or(&[][..], |(_, claims)| &claims[..]),
        );
        let item = match row {
            Finished::Missing => Stated::Missing,
            Finished::Ambiguous => Stated::Ambiguous,
            Finished::One(by) => self
                .bind(table, by)
                .map_or(Stated::Ambiguous, Stated::Declared),
        };
        let held = stated.map(address).or_else(|| claims.map(address));
        record_row(self.item_form(table), path, held, |state| {
            if let Stated::Declared(target) = item {
                state(target.file.path.as_str());
            }
        });
        if let Some(plain) = super::test_build::normal(path) {
            return self.test_declarations(item, self.item(table, &plain));
        }
        item
    }

    /// Whether a type or value claims `path`.
    pub(super) fn has_item(&self, table: TableName, path: &[String]) -> bool {
        if path
            .first()
            .is_some_and(|key| super::test_build::is_test(key))
        {
            return !matches!(self.item(table, path), Stated::Missing);
        }
        let stated = self.stated.row(table, path).map(address);
        let held = stated.or_else(|| self.claims_at(table, path).map(address));
        record_presence(self.item_form(table), path, held);
        held.is_some()
    }

    /// Whether a type or value lies at `prefix` or below.
    pub(super) fn item_below(&self, table: TableName, prefix: &[String]) -> bool {
        record_below(self.item_form(table), prefix);
        self.stated.below(table, prefix)
            || self.item_stage == Stage::FINISHED && self.aliases.below(table, prefix)
            || super::test_build::normal(prefix).is_some_and(|plain| self.item_below(table, &plain))
    }
}

#[cfg(test)]
mod tests {
    use rift_core::declaration_address;

    use super::*;

    fn path(text: &str) -> ProjectPath {
        ProjectPath::new(text).expect("path")
    }

    fn names(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|&part| part.to_owned()).collect()
    }

    /// An alias at `key` onto the declaration `ordinal` of the file `file`.
    fn alias(key: &[&str], file: &str, ordinal: u32) -> Alias {
        Alias {
            key: PathKey::new(key),
            path: file.into(),
            name: "Item".into(),
            declaration_ordinal: 0,
            onto: Some((TableName::Types, Contributor::declared(path(file), ordinal))),
        }
    }

    #[test]
    fn an_address_gives_back_the_path_and_the_name_it_was_formed_from() {
        for (path, name) in [
            ("src/lib.rs", "Item"),
            ("src/a b/caf\u{e9}.rs", "Outer::<A/B>::r#type"),
            ("src/100%.rs", "a%2Fb#1"),
        ] {
            for ordinal in [0, 1, 12] {
                let address = declaration_address("rust", path, name, ordinal);
                let expected = Some((path.to_owned(), name.to_owned(), ordinal));
                assert_eq!(rust_declaration(&address), expected, "{address}");
            }
        }
        let python = declaration_address("python", "src/lib.py", "Item", 0);
        assert_eq!(rust_declaration(&python), None);
        assert_eq!(rust_declaration("rift://rust/Item"), None);
    }

    #[test]
    fn a_step_before_the_aliases_reads_none_and_a_later_one_reads_them() {
        const KEY: [&str; 2] = ["app", "Named"];
        let mut aliases = AliasRows::default();
        aliases.replace(vec![(path("src/lib.rs"), vec![alias(&KEY, "src/a.rs", 0)])]);
        let mut namespaces = Namespaces {
            aliases: Arc::new(aliases),
            ..Namespaces::default()
        };
        let (key, below) = (names(&KEY), names(&["app"]));
        for (stage, seen) in [(super::super::STATED, false), (Stage::FINISHED, true)] {
            namespaces.item_stage = stage;
            assert_eq!(namespaces.has_item(TableName::Types, &key), seen);
            assert_eq!(namespaces.item_below(TableName::Types, &below), seen);
            assert!(!namespaces.has_item(TableName::Values, &key));
        }
    }

    #[test]
    fn several_aliases_of_one_key_leave_it_ambiguous_until_one_is_left() {
        const KEY: [&str; 2] = ["app", "Named"];
        let [first, second] = ["src/a.rs", "src/b.rs"].map(path);
        let item = Contributor::declared(path("src/item.rs"), 0);
        let claimed = |rows: &AliasRows, expected| {
            let claims = rows.claims(TableName::Types, &names(&KEY));
            let claims = claims.map_or(&[][..], |(_, claims)| &claims[..]);
            assert_eq!(Finished::of(None, claims), expected);
        };
        // Two files give the one declaration the same name.
        let named = || vec![alias(&KEY, "src/item.rs", 0)];
        let mut rows = AliasRows::default();
        rows.replace(vec![(first.clone(), named()), (second.clone(), named())]);
        claimed(&rows, Finished::Ambiguous);

        rows.replace(vec![(first.clone(), Vec::new())]);
        claimed(&rows, Finished::One(&item));
        let mut fresh = AliasRows::default();
        fresh.replace(vec![(second.clone(), named())]);
        assert_eq!(rows, fresh);

        rows.replace(vec![(second, Vec::new())]);
        assert_eq!(rows, AliasRows::default());
    }
}
