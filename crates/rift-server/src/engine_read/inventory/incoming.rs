//! The Rust and Java declarations of a project that can have an edge to one of its types.
//!
//! These languages write the type of a declaration, so its text tells whether it can name a
//! type. In the other languages a declaration can leave its type out, and [`infers_types`]
//! tells them apart: there each declaration is asked about.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_error::RiftError;
use rift_index::IndexedFile;
use rift_lsp::LineIndex;
use rift_protocol::language::ShippedLanguage;
use rift_protocol::read::{Language, SymbolAddress, SymbolKind, TraversalDirection};
use rift_syntax::{
    ByteRange, RustKeyword, RustStandardMacro, RustSymbolKind, StaticFacts, SyntaxSymbol,
};

use super::{EngineInventoryFile, EngineInventorySelection, InventoryPosition, targets, types};
use crate::traversal::graph_bindings;
use crate::{EnginePool, ReadService};

/// Whether most declarations of `language` can leave out their type.
#[must_use]
pub fn infers_types(language: &Language) -> bool {
    !matches!(
        ShippedLanguage::of(language),
        Some(ShippedLanguage::Java | ShippedLanguage::Rust)
    )
}

/// One type of the project, and what a source has to write to name it.
struct Wanted<'read> {
    address: &'read SymbolAddress,
    /// The language of the files that can name it.
    language: ShippedLanguage,
    /// The declarations of the type.
    declared: Vec<(&'read ProjectPath, ByteRange)>,
    /// Its name, each name the project gives it in a `use`, and each macro that writes one
    /// of them.
    names: BTreeSet<&'read str>,
    /// Whether a macro that names it can write a `use`, which can give it another name, or a
    /// file names it whose `use` items are not told. Any name can then mean it.
    any_name: bool,
}

impl ReadService {
    /// Groups by file the questions that find each edge of `selection` that reaches
    /// `address`, a type of the project, from a Rust or a Java declaration.
    ///
    /// Such an edge leaves a declaration that names the type, or one of the few whose type is
    /// inferred, so the others are left out. An edge that starts elsewhere can be among the
    /// answers too.
    ///
    /// # Errors
    /// Returns an identity, source position, or declaration coverage failure, and
    /// `read_cancelled` once `stopped` answers true.
    pub fn engine_incoming_files(
        &self,
        address: &SymbolAddress,
        engines: &EnginePool,
        selection: EngineInventorySelection,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Vec<EngineInventoryFile>, RiftError> {
        let Some(wanted) = Wanted::read(self, address, stopped)? else {
            return Ok(Vec::new());
        };
        let mut files = Vec::new();
        for file in files_of(self, wanted.language) {
            if stopped() {
                return rift_error::errors::server::read_cancelled().fail();
            }
            if engines.engine_for(file.syntax().language()).is_some() {
                files.extend(wanted.questions(self, file, selection)?);
            }
        }
        Ok(files)
    }
}

/// The files of the project in `language`.
fn files_of(reads: &ReadService, language: ShippedLanguage) -> impl Iterator<Item = &IndexedFile> {
    let files = reads.index().files();
    files.filter(move |file| ShippedLanguage::of(file.syntax().language()) == Some(language))
}

impl<'read> Wanted<'read> {
    /// `None` for a type that no Rust and no Java source can name.
    fn read(
        reads: &'read ReadService,
        address: &'read SymbolAddress,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, RiftError> {
        let language = match ShippedLanguage::of(&address.language()) {
            Some(ShippedLanguage::Rust) => ShippedLanguage::Rust,
            Some(
                ShippedLanguage::Java | ShippedLanguage::Kotlin | ShippedLanguage::KotlinScript,
            ) => ShippedLanguage::Java,
            _ => return Ok(None),
        };
        let mut wanted = Self {
            address,
            language,
            declared: Vec::new(),
            names: BTreeSet::new(),
            any_name: false,
        };
        for declaration in graph_bindings(reads.index(), address)? {
            let symbol = declaration.symbol;
            wanted.names.insert(rift_syntax::plain_name(&symbol.name));
            wanted
                .declared
                .push((declaration.file.path(), symbol.range));
        }
        if language == ShippedLanguage::Rust {
            wanted.follow_rust_names(reads, stopped)?;
        }
        Ok(Some(wanted))
    }

    /// Adds the names that a `use` of the project gives the type, and the macros that write one
    /// of them. Java has no other name for a type.
    ///
    /// A `type` item gives no other name here: a declaration written with an alias has its edge
    /// to the alias.
    fn follow_rust_names(
        &mut self,
        reads: &'read ReadService,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(), RiftError> {
        let mut links = Links::new();
        let mut macros = Vec::new();
        let mut opaque = Vec::new();
        let mut unread = Vec::new();
        for file in files_of(reads, ShippedLanguage::Rust) {
            if stopped() {
                return rift_error::errors::server::read_cancelled().fail();
            }
            if let Some(renames) = rift_syntax::rust_renames(file.source()) {
                for rename in renames {
                    links.entry(rename.from).or_default().push(rename.to);
                }
            } else {
                unread.push(file.source());
            }
            let Some(facts) = file.syntax().static_facts() else {
                continue;
            };
            for definition in facts.rust_macro_definitions() {
                let name = rift_syntax::plain_name(targets::text(file, definition.name)?);
                macros.push((name, targets::text(file, definition.item)?));
            }
            opaque.extend(opaque_items(file, facts)?);
        }
        follow(&mut self.names, &links, stopped)?;
        // An untold rename starts at a name that its file writes.
        self.any_name = unread.iter().any(|source| self.writes_one(source));
        if !self.any_name {
            let importing = Importing::read(&macros, stopped)?;
            let mut definitions = macros.iter();
            self.any_name = definitions
                .any(|(name, text)| importing.names.contains(name) && self.writes_one(text))
                || opaque
                    .iter()
                    .any(|item| self.writes_one(item) && importing.can_rename(item));
        }
        for (name, text) in &macros {
            for written in rift_syntax::names_in(text) {
                links.entry(written).or_default().push(*name);
            }
        }
        follow(&mut self.names, &links, stopped)
    }

    /// Whether `text` writes one of the names.
    fn writes_one(&self, text: &str) -> bool {
        rift_syntax::names_in(text).any(|name| self.names.contains(name))
    }

    /// What to ask about `file`, or `None` when nothing in it can have an edge to the type.
    fn questions(
        &self,
        reads: &ReadService,
        file: &IndexedFile,
        selection: EngineInventorySelection,
    ) -> Result<Option<EngineInventoryFile>, RiftError> {
        let source = file.source();
        let is_java = self.language == ShippedLanguage::Java;
        let symbols = file.syntax().symbols();
        let places = self.places(source);
        let java_infers = is_java && rift_syntax::java_infers(source);
        let infers = |symbol: &SyntaxSymbol| {
            selection.types.definitions
                && if is_java {
                    java_infers && rift_syntax::java_infers_kind(symbol.kind)
                } else {
                    RustSymbolKind::Closure.matches(symbol.kind)
                }
        };
        let is_named = self.any_name || !places.is_empty();
        if !is_named && !symbols.iter().any(infers) {
            return Ok(None);
        }
        let declared_types = if selection.types.definitions {
            types::declared_types(file)?
        } else {
            BTreeMap::new()
        };
        let heritage = selection.types.extends || selection.types.implements;
        let lines = LineIndex::new(source);
        let mut group = EngineInventoryFile::new(file, reads.index().root())?;
        for (position, symbol) in symbols.iter().enumerate() {
            let Some(seed) = reads.index().symbol_fqdn_at(file.path(), position)? else {
                continue;
            };
            group.seeds.insert(seed.clone());
            let Some(name) = symbol.name_range else {
                continue;
            };
            let written = declared_types.get(&name.start);
            let naming: Option<Vec<usize>> = written.map(|offsets| {
                let offsets = offsets.iter().copied();
                offsets
                    .filter(|at| self.can_start_at(source, *at))
                    .collect()
            });
            // The range of a Java field holds its name alone, so its file decides.
            let can_reach = infers(symbol)
                || if is_java {
                    is_named
                } else {
                    self.any_name || self.touches(file.path(), &places, symbol.range)
                };
            let is_type = heritage && symbol.kinds.contains(&SymbolKind::Type);
            let is_inferred = selection.types.definitions && naming.is_none();
            let asked = can_reach && (is_type || is_inferred);
            if !asked && naming.as_ref().is_none_or(Vec::is_empty) {
                continue;
            }
            let mut position =
                InventoryPosition::new(seed, (symbol, name), naming.as_deref(), &lines)?;
            if position.symbol != *self.address {
                // The implementations of another type have no edge to this one.
                position.implementation_kind = None;
            }
            group.positions.push(position);
        }
        let named = |text: &str| self.can_name(text);
        if heritage && targets::writes_header(file, selection, &named)? {
            // Each header is placed by the captured edges of the file's declarations.
            reads.adjacent_uses(&group.seeds, TraversalDirection::Out)?;
        }
        group.target_sites = targets::sites(reads, file, &group.seeds, selection, &named)?;
        let empty = group.positions.is_empty() && group.target_sites.is_empty();
        Ok((!empty).then_some(group))
    }

    /// Where `source` writes one of the names, in source order.
    fn places(&self, source: &str) -> Vec<u64> {
        rift_syntax::placed_names(source)
            .filter(|(_, name)| self.names.contains(name))
            .map(|(at, _)| at as u64)
            .collect()
    }

    /// Whether the declaration at `range` names the type or lies in it, as a variant does.
    fn touches(&self, path: &ProjectPath, places: &[u64], range: ByteRange) -> bool {
        let first = places.partition_point(|at| *at < range.start);
        places.get(first).is_some_and(|at| *at < range.end)
            || self
                .declared
                .iter()
                .any(|(file, own)| *file == path && own.encloses(range))
    }

    /// Whether the name that starts at `offset` can mean the type.
    fn can_start_at(&self, source: &str, offset: usize) -> bool {
        source
            .get(offset..)
            .is_none_or(|rest| self.is_wanted(rift_syntax::leading_name(rest)))
    }

    /// Whether a name in `text` can mean the type.
    fn can_name(&self, text: &str) -> bool {
        let mut names = rift_syntax::names_in(text).peekable();
        names.peek().is_none() || names.any(|name| self.is_wanted(name))
    }

    /// `Self` stands for the type of its `impl` block, and `_` for any type.
    fn is_wanted(&self, name: &str) -> bool {
        self.any_name
            || name.is_empty()
            || RustKeyword::Placeholder.matches(name)
            || RustKeyword::SelfType.matches(name)
            || self.names.contains(name)
    }
}

/// The items of `file` that a macro or an attribute can turn into other items of a module.
fn opaque_items<'file>(
    file: &'file IndexedFile,
    facts: &StaticFacts,
) -> Result<Vec<&'file str>, RiftError> {
    let barriers = facts.rust_macro_barriers().iter();
    barriers
        .filter(|barrier| barrier.expands && !barrier.block)
        .map(|barrier| targets::text(file, barrier.item))
        .collect()
}

/// Other names by the name they lead from.
type Links<'read> = BTreeMap<&'read str, Vec<&'read str>>;

/// Adds to `names` each name that `links` lead to from one of them, and reads the links of a
/// name once.
///
/// # Errors
/// Returns `read_cancelled` once `stopped` answers true.
fn follow<'read>(
    names: &mut BTreeSet<&'read str>,
    links: &Links<'read>,
    stopped: &dyn Fn() -> bool,
) -> Result<(), RiftError> {
    let mut open: Vec<_> = names.iter().copied().collect();
    while let Some(name) = open.pop() {
        if stopped() {
            return rift_error::errors::server::read_cancelled().fail();
        }
        for other in links.get(name).into_iter().flatten().copied() {
            if names.insert(other) {
                open.push(other);
            }
        }
    }
    Ok(())
}

/// The macros of the project that can write a `use`, which is how one gives a type another
/// name.
struct Importing<'read> {
    /// The macros with a `use` in their text, and those that call one of them or a macro the
    /// project does not define.
    names: BTreeSet<&'read str>,
    /// Each macro of the project.
    defined: BTreeSet<&'read str>,
}

impl<'read> Importing<'read> {
    /// Reads `macros`, the name and the text of each definition of the project.
    fn read(
        macros: &[(&'read str, &'read str)],
        stopped: &dyn Fn() -> bool,
    ) -> Result<Self, RiftError> {
        let mut importing = Self {
            names: BTreeSet::new(),
            defined: macros.iter().map(|(name, _)| *name).collect(),
        };
        let mut callers = Links::new();
        for (name, text) in macros {
            for called in rift_syntax::rust_macro_calls(text).into_iter().flatten() {
                callers.entry(called).or_default().push(*name);
            }
            if importing.writes_use(text) {
                importing.names.insert(*name);
            }
        }
        follow(&mut importing.names, &callers, stopped)?;
        Ok(importing)
    }

    /// Whether `text` has a `use`, or calls one of the macros in `names` or a macro that
    /// neither the project nor the standard library defines.
    fn writes_use(&self, text: &str) -> bool {
        rift_syntax::rust_words(text).any(|word| RustKeyword::Use.matches(word))
            || rift_syntax::rust_macro_calls(text)
                .into_iter()
                .any(|called| {
                    called.is_none_or(|name| {
                        self.names.contains(name)
                            || (!self.defined.contains(name)
                                && RustStandardMacro::parse(name).is_none())
                    })
                })
    }

    /// Whether the expansion of `item` can give another name to a type it names: that of a
    /// `use`, of a module with a `use`, and of a macro that can write one.
    fn can_rename(&self, item: &str) -> bool {
        let mut words = rift_syntax::rust_words(item).peekable();
        if words
            .next_if(|word| RustKeyword::Pub.matches(word))
            .is_some()
            && words.next_if_eq(&"(").is_some()
        {
            words.by_ref().find(|word| *word == ")");
        }
        if words
            .next_if(|word| RustKeyword::Use.matches(word))
            .is_some()
        {
            return true;
        }
        if words
            .next_if(|word| RustKeyword::Mod.matches(word))
            .is_some()
        {
            return self.writes_use(item);
        }
        // The path of a macro, up to its `!`.
        let mut joined = true;
        for word in words {
            match word {
                "!" => return self.writes_use(item),
                ":" => joined = true,
                _ if joined => joined = false,
                _ => return false,
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeSet;

    use super::{Importing, Links, follow};

    #[test]
    fn each_name_is_followed_once() -> Result<(), rift_error::RiftError> {
        const NAMES: usize = 1_000;

        let names: Vec<_> = (0..NAMES).map(|name| format!("N{name:04}")).collect();
        let mut links = Links::new();
        for pair in names.windows(2) {
            // Each name leads to the one that sorts before it.
            links.entry(&pair[1]).or_default().push(&pair[0]);
            links.entry(&pair[0]).or_default().push(&pair[1]);
        }
        let asked = Cell::new(0);
        let count = |stop_at: usize| {
            asked.set(asked.get() + 1);
            asked.get() > stop_at
        };
        let last = names[NAMES - 1].as_str();
        let mut found = BTreeSet::from([last]);
        follow(&mut found, &links, &|| count(usize::MAX))?;
        assert_eq!(found.len(), NAMES);
        assert_eq!(asked.get(), NAMES);

        asked.set(0);
        let mut found = BTreeSet::from([last]);
        assert!(follow(&mut found, &links, &|| count(10)).is_err());
        assert_eq!(asked.get(), 11);
        Ok(())
    }

    #[test]
    fn a_macro_renames_only_with_a_use() -> Result<(), rift_error::RiftError> {
        let macros = [
            (
                "listed",
                "macro_rules! listed { ($t:ty) => { impl Shape for $t {} } }",
            ),
            (
                "nested",
                "macro_rules! nested { ($t:ty) => { listed!($t); vec![1]; } }",
            ),
            (
                "shown",
                "macro_rules! shown { ($($t:tt)*) => { pub use $($t)*; } }",
            ),
            (
                "wrapped",
                "macro_rules! wrapped { ($t:ident) => { crate::shown!($t); } }",
            ),
            (
                "handed",
                "macro_rules! handed { ($t:ident) => { outside!($t); } }",
            ),
            (
                "apply",
                "macro_rules! apply { ($t:ident, $($m:tt)+) => { $($m)+!($t); } }",
            ),
        ];
        let importing = Importing::read(&macros, &|| false)?;
        for (item, expected) in [
            ("listed!(Held);", false),
            ("nested!(Held);", false),
            ("thread_local! { static HELD: Held = Held; }", false),
            ("listed!(use base::Held as Other);", true),
            ("shown!(base::Held as Other);", true),
            ("wrapped!(Held);", true),
            ("handed!(Held);", true),
            ("apply!(Held, crate::shown);", true),
            ("outside!(Held);", true),
            ("other::listed!(Held);", true),
            ("pub(crate) use base::Held;", true),
            ("pub mod inner { use base::Held; }", true),
            ("mod inner { struct Held; }", false),
            ("struct Held { field: outside!(u8) }", false),
        ] {
            assert_eq!(importing.can_rename(item), expected, "{item}");
        }
        Ok(())
    }
}
