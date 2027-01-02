//! The types that callables declare, and the types a file names in each other crate that
//! compiles it.
//!
//! The step of a file ([`super::members`]) finds these types with those its implementations
//! and fields name, and they are held and run again together. A lookup reads the result of
//! the file that declares the callable or the field it names.

use std::mem::size_of;

use rift_protocol::identity::SymbolAddress;
use rift_protocol::read::SymbolKind;
use rift_syntax::{ByteRange, RustKeyword, RustSymbolKind, StaticFacts, SyntaxFacts, SyntaxSymbol};

use super::super::replay::lookups::{Asked, declaration_key, record_row};
use super::members::{Implemented, TypeOwner, TypePlace};
use super::stated_rows::second_address;
use super::{
    CallableReturn, FieldType, File, NamedType, Namespaces, ReadCrate, TableName, Target, Work,
    inherent_member,
};
use crate::analyzer::module::RustConfigurations;
use crate::static_resolution::{StaticSource, admitted_facts};

/// Opens a file as another crate that compiles it reads it.
pub(super) struct Opening<'a, 'source> {
    configurations: RustConfigurations<'a>,
    admitted: &'a (dyn Fn(Target<'source>) -> bool + Sync),
}

impl<'a, 'source> Opening<'a, 'source> {
    pub(super) fn new(
        configurations: RustConfigurations<'a>,
        admitted: &'a (dyn Fn(Target<'source>) -> bool + Sync),
    ) -> Self {
        Self {
            configurations,
            admitted,
        }
    }

    fn open(
        &self,
        document: &'source StaticSource<'source>,
        facts: &'source StaticFacts,
        work: &mut Work,
    ) -> Option<File<'source>> {
        let configuration = self
            .configurations
            .for_file(document.path.as_str(), document.placement.rust_package());
        File::new(document, facts, Some(&configuration), &self.admitted, work)
    }

    /// The file `primary` in the crate at `context` among its crate contexts.
    fn context(
        &self,
        primary: &File<'source>,
        context: usize,
        work: &mut Work,
    ) -> Option<File<'source>> {
        let mut file = self.open(primary.document, primary.facts, work)?;
        file.rust_crate_context = Some(context);
        Some(file)
    }

    /// `file` as each other crate and at each other placement that compiles it.
    pub(super) fn others(
        &self,
        namespaces: &Namespaces<'source>,
        file: &File<'source>,
        work: &mut Work,
    ) -> Vec<File<'source>> {
        let path = file.document.path.as_str();
        let mut others = Vec::new();
        for context in 0..namespaces.crate_contexts_of(path) {
            others.extend(self.context(file, context, work));
        }
        for &document in namespaces.placed.get(path).into_iter().flatten() {
            others.extend(self.placed(document, work));
        }
        for other in &others {
            namespaces.select_build(other);
        }
        others
    }

    /// The file `document` at the placement it states.
    fn placed(
        &self,
        document: &'source StaticSource<'source>,
        work: &mut Work,
    ) -> Option<File<'source>> {
        self.open(document, admitted_facts(document)?, work)
    }
}

/// The types the fields and the callables of a file declare, read in one crate.
#[derive(Clone, Debug, Default)]
pub(super) struct ReadRows {
    /// By the place among the declarations of the file, in order.
    fields: Box<[(usize, TypeOwner)]>,
    /// By the place among the declared types of the file, in the order of the names these
    /// belong to. No two have one name.
    returns: Box<[(usize, TypeOwner)]>,
}

/// A held type with its place in the results, which stay as they are while a publication is
/// read.
type HeldOwner<'rows> = &'rows (usize, TypeOwner);

impl ReadRows {
    pub(super) fn of<'source>(
        namespaces: &Namespaces<'source>,
        file: &File<'source>,
        work: &mut Work,
    ) -> Self {
        Self {
            fields: namespaces.field_owners(file, work),
            returns: namespaces.return_owners_of(file, work),
        }
    }

    /// The type of the field at `ordinal` among the declarations of the file.
    pub(super) fn field(&self, ordinal: usize) -> Option<&TypeOwner> {
        let at = self.fields.binary_search_by_key(&ordinal, |row| row.0);
        Some(&self.fields[at.ok()?].1)
    }

    /// The type of the field named at `name`.
    fn field_named(&self, facts: &SyntaxFacts, name: ByteRange) -> Option<HeldOwner<'_>> {
        let symbols = facts.symbols();
        let is_named = |(ordinal, _): &HeldOwner<'_>| {
            let symbol = symbols.get(*ordinal);
            symbol.is_some_and(|symbol| symbol.name_range == Some(name))
        };
        self.fields.iter().find(is_named)
    }

    /// The type the callable or field named at `name` declares, and where it is written.
    fn returned(&self, facts: &StaticFacts, name: ByteRange) -> Option<(HeldOwner<'_>, ByteRange)> {
        let declared = facts.declared_types();
        let named = |at: usize| declared.get(at).map(|(name, _)| *name);
        let at = self
            .returns
            .binary_search_by(|(at, _)| named(*at).cmp(&Some(name)));
        let row = &self.returns[at.ok()?];
        declared.get(row.0).map(|(_, written)| (row, *written))
    }

    /// The fields with a type, and the types.
    pub(super) fn fields<'rows, 'facts>(
        &'rows self,
        facts: &'facts SyntaxFacts,
    ) -> impl Iterator<Item = (&'facts SyntaxSymbol, &'rows TypeOwner)> {
        let symbols = facts.symbols();
        let fields = self.fields.iter();
        fields.filter_map(move |(ordinal, owner)| Some((symbols.get(*ordinal)?, owner)))
    }

    /// The callables and fields whose declared type names something, and the types.
    pub(super) fn returns<'rows, 'facts>(
        &'rows self,
        facts: &'facts SyntaxFacts,
    ) -> impl Iterator<Item = (&'facts SyntaxSymbol, &'rows TypeOwner)> {
        let declared = facts.static_facts();
        // The declarations are gone through only for a file with such a type.
        let symbols = if self.returns.is_empty() {
            &[][..]
        } else {
            facts.symbols()
        };
        symbols.iter().filter_map(move |symbol| {
            let ((_, owner), _) = self.returned(declared?, symbol.name_range?)?;
            Some((symbol, owner))
        })
    }

    /// Every type with the place of the declaration that names it.
    #[cfg(test)]
    pub(super) fn lists(&self) -> impl Iterator<Item = &(usize, TypeOwner)> {
        self.fields.iter().chain(&self.returns)
    }

    pub(super) fn owners(&self) -> impl Iterator<Item = &TypeOwner> {
        let rows = self.fields.iter().chain(&self.returns);
        rows.map(|(_, owner)| owner)
    }

    pub(super) fn owners_mut(&mut self) -> impl Iterator<Item = &mut TypeOwner> {
        let rows = self.fields.iter_mut().chain(&mut self.returns);
        rows.map(|(_, owner)| owner)
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.owners().fold(0, |bytes, owner| {
            bytes
                .saturating_add(size_of::<(usize, TypeOwner)>())
                .saturating_add(owner.heap_bytes())
        })
    }
}

/// A method of an implementation at another placement of its file.
#[derive(Clone, Debug)]
pub(super) struct PlacedMethod {
    /// The place among the declarations of the file.
    pub(super) ordinal: usize,
    pub(super) name: Box<str>,
    /// The place among the implementations of the file.
    pub(super) implementation: usize,
    pub(super) implemented: Implemented,
}

impl PlacedMethod {
    pub(super) fn bytes(&self) -> usize {
        size_of::<Self>()
            .saturating_add(self.name.len())
            .saturating_add(self.implemented.heap_bytes())
    }
}

/// What a file names at one of its other placements.
#[derive(Default)]
pub(super) struct PlacedTypes {
    pub(super) methods: Box<[PlacedMethod]>,
    pub(super) read: ReadRows,
}

impl PlacedTypes {
    pub(super) fn of<'source>(
        namespaces: &Namespaces<'source>,
        document: &'source StaticSource<'source>,
        opening: &Opening<'_, 'source>,
        work: &mut Work,
    ) -> Self {
        let Some(file) = opening.placed(document, work) else {
            return Self::default();
        };
        namespaces.select_build(&file);
        let written = file.facts.inherent_impls();
        let mut methods = Vec::new();
        for (ordinal, symbol) in document.facts.symbols().iter().enumerate() {
            work.charge();
            if !symbol.kinds.contains(&SymbolKind::Callable) || file.conditional(symbol.item_range)
            {
                continue;
            }
            let place = inherent_member(&file, symbol)
                .and_then(|implementation| written.element_offset(implementation));
            let target = Target {
                file: document,
                symbol,
            };
            let Some(place) = place.filter(|_| (opening.admitted)(target)) else {
                continue;
            };
            methods.push(PlacedMethod {
                ordinal,
                name: symbol.name.as_str().into(),
                implementation: place,
                implemented: namespaces.implemented_type(&file, &written[place], work),
            });
        }
        let is_module = document.placement.module().is_some();
        let read = is_module.then(|| ReadRows::of(namespaces, &file, work));
        Self {
            methods: methods.into(),
            read: read.unwrap_or_default(),
        }
    }
}

/// The types `file` names in each other crate that compiles it, by the position of that
/// crate among its crate contexts.
pub(super) fn context_rows<'source>(
    namespaces: &Namespaces<'source>,
    file: &File<'source>,
    opening: &Opening<'_, 'source>,
    work: &mut Work,
) -> Box<[ReadRows]> {
    let count = namespaces.crate_contexts_of(file.document.path.as_str());
    let read = |context| {
        let opened = opening.context(file, context, work);
        opened.map_or_else(ReadRows::default, |file| {
            namespaces.select_build(&file);
            ReadRows::of(namespaces, &file, work)
        })
    };
    (0..count).map(read).collect()
}

impl<'source> Namespaces<'source> {
    /// What the types of the fields of `file` name.
    fn field_owners(&self, file: &File<'source>, work: &mut Work) -> Box<[(usize, TypeOwner)]> {
        let mut owners = Vec::new();
        for (ordinal, symbol) in file.document.facts.symbols().iter().enumerate() {
            let field = Target {
                file: file.document,
                symbol,
            };
            if !RustSymbolKind::Field.matches(symbol.kind) || !self.available(field) {
                continue;
            }
            let named = self.named_field_type(file, field, work);
            let owner = named.map(|named| TypeOwner::capture(named, file, self.sources()));
            owners.extend(owner.map(|owner| (ordinal, owner)));
        }
        owners.into()
    }

    /// What the declared types of the callables and fields of `file` name.
    fn return_owners_of(&self, file: &File<'source>, work: &mut Work) -> Box<[(usize, TypeOwner)]> {
        let sources = self.sources();
        let mut owners = Vec::new();
        for (at, &(name, written)) in file.facts.declared_types().iter().enumerate() {
            work.charge();
            let Some((named, own_trait)) = self.named_return(file, name, written, work) else {
                continue;
            };
            let named = named.map(|named| TypeOwner::capture(named, file, sources));
            let own_trait = own_trait.map(|target| TypePlace::capture((target, None), sources));
            let owner = match (named, own_trait) {
                (Some(TypeOwner::Member(path)), Some(Some(own_trait))) => {
                    Some(TypeOwner::MemberOr(Box::new((path, own_trait))))
                }
                (None, Some(Some(own_trait))) => Some(TypeOwner::Declared(own_trait)),
                (_, Some(None)) => Some(TypeOwner::Unplaced),
                (named, _) => named,
            };
            owners.extend(owner.map(|owner| (at, owner)));
        }
        let declared = file.facts.declared_types();
        owners.sort_unstable_by_key(|(at, _)| declared[*at].0);
        owners.into()
    }

    /// What the type `written` of the callable or field named at `name` names in the crate
    /// `file` is read in. Unless that is an item, the trait around a callable that returns
    /// `Self` stands beside it.
    fn named_return(
        &self,
        file: &File<'source>,
        name: ByteRange,
        written: ByteRange,
        work: &mut Work,
    ) -> Option<(Option<NamedType<'source>>, Option<Target<'source>>)> {
        if file.declared_types.get(&name).copied().flatten() != Some(written)
            || file.conditional(written)
        {
            return None;
        }
        let callable = file.target_at(name).filter(|target| {
            target.symbol.kinds.contains(&SymbolKind::Callable)
                || RustSymbolKind::Field.matches(target.symbol.kind)
        })?;
        let named = self.named_edge_type(file, written, work);
        let returns_self = file
            .text(written)
            .is_some_and(|text| RustKeyword::SelfType.matches(text));
        if matches!(named, Some(NamedType::Item(..))) || !returns_self {
            return Some((named, None));
        }
        let own_trait = callable.symbol.container.as_deref();
        let own_trait = own_trait.and_then(|container| file.qualified_target(container));
        let own_trait = own_trait.filter(|target| {
            RustSymbolKind::Trait.matches(target.symbol.kind) && self.available(*target)
        });
        Some((named, own_trait))
    }

    /// The return owner found without the held rows. The count of the step stands for this
    /// work as well.
    fn declared_return(
        &self,
        file: &File<'source>,
        name: ByteRange,
        written: ByteRange,
    ) -> Option<CallableReturn<'source>> {
        let (named, own_trait) = self.named_return(file, name, written, &mut Work::new())?;
        let reader = ReadCrate::reader(file);
        let (owner, ended) = named
            .and_then(|named| self.named_target(file, named))
            .or_else(|| own_trait.map(|target| (target, reader)))?;
        Some(CallableReturn {
            owner,
            written,
            ended: (ended != reader).then_some(ended),
        })
    }

    /// The answer to a lookup of `key` in the return owners `table`, which held results give as
    /// `found`. `again` looks up a type without a place.
    fn read_return<Q: Asked + ?Sized>(
        &self,
        (table, key): (TableName, &Q),
        found: Option<(HeldOwner<'_>, ByteRange)>,
        again: impl FnOnce(ByteRange) -> Option<CallableReturn<'source>>,
    ) -> Option<CallableReturn<'source>> {
        let returned = found.and_then(|(row, written)| match self.bind_owner(&row.1) {
            Ok(named) => named.map(|FieldType { owner, ended }| CallableReturn {
                owner,
                written,
                ended,
            }),
            Err(_) => again(written),
        });
        let held = found.filter(|_| returned.is_some());
        let held = held.map(|(row, _)| std::ptr::from_ref(row).addr());
        record_row(table.into(), key, held, |state| {
            if let Some(returned) = &returned {
                state(returned.owner.file.path.as_str());
            }
        });
        returned
    }

    /// The return owner of `callable`, read in the own crate of its file.
    pub(super) fn own_return(&self, callable: Target<'source>) -> Option<CallableReturn<'source>> {
        let path = callable.file.path.as_str();
        let name = callable.symbol.name_range?;
        let file = self.source_files.0.get(path);
        let rows = file.zip(self.types.rows(path));
        let found = rows.and_then(|(file, rows)| rows.own.returned(file.facts, name));
        let key = declaration_key(path, callable.symbol);
        self.read_return((TableName::ReturnOwners, &key), found, |written| {
            self.declared_return(file?, name, written)
        })
    }

    /// The return owner of the same callable at the other placement of the file in `module`.
    pub(super) fn shared_return(
        &self,
        callable: Target<'source>,
        module: &'source SymbolAddress,
    ) -> Option<CallableReturn<'source>> {
        let path = callable.file.path.as_str();
        let name = callable.symbol.name_range?;
        let placed = self.placed.get(path).map_or(&[][..], Vec::as_slice);
        let is_at = |document: &&StaticSource<'_>| document.placement.module() == Some(module);
        let found = placed.iter().rposition(is_at).and_then(|at| {
            let rows = self.types.rows(path)?.placed.get(at)?;
            rows.returned(placed[at].facts.static_facts()?, name)
        });
        let key = (declaration_key(path, callable.symbol), module);
        self.read_return((TableName::SharedReturnOwners, &key), found, |_| None)
    }

    /// The return owner of the same callable in the other crate at `context` that compiles the
    /// file: a library and the binary named after its package share one crate name, and each
    /// resolves the type in its own module tree.
    pub(super) fn context_return(
        &self,
        callable: Target<'source>,
        context: usize,
    ) -> Option<CallableReturn<'source>> {
        let path = callable.file.path.as_str();
        let name = callable.symbol.name_range?;
        let rows = self.source_files.0.get(path).zip(self.types.rows(path));
        let found = rows.and_then(|(file, rows)| {
            let rows = rows.contexts.get(context)?;
            rows.returned(file.facts, name)
        });
        let key = (declaration_key(path, callable.symbol), context);
        self.read_return((TableName::ContextReturnOwners, &key), found, |_| None)
    }

    /// The type of `field` in the other crate at `context` that compiles its file.
    pub(super) fn context_field(
        &self,
        field: Target<'source>,
        context: usize,
    ) -> Option<FieldType<'source>> {
        let path = field.file.path.as_str();
        let name = field.symbol.name_range?;
        let rows = self.source_files.0.get(path).zip(self.types.rows(path));
        let found = rows.and_then(|(file, rows)| {
            let rows = rows.contexts.get(context)?;
            rows.field_named(file.document.facts, name)
        });
        let declared = found.and_then(|row| self.bind_owner(&row.1).ok().flatten());
        let held = found.filter(|_| declared.is_some());
        let held = held.map(|row| std::ptr::from_ref(row).addr());
        let form = TableName::ContextFieldTypes.into();
        let key = (declaration_key(path, field.symbol), context);
        record_row(form, &key, held, |state| {
            if let Some(declared) = &declared {
                state(declared.owner.file.path.as_str());
            }
        });
        declared
    }

    /// The type of the field at `path`, read in the own crate of the file that declares it,
    /// or at the other placement that states the field.
    pub(super) fn own_field(&self, path: &[String]) -> Option<FieldType<'source>> {
        let row = self.stated.row(TableName::Fields, path);
        let declared = row.and_then(|(_, by)| {
            let by = by.named()?;
            let types = self.types.rows(by.path.as_str())?;
            let owner = types.stated_field(by)?;
            self.bind_owner(owner).unwrap_or_else(|_| {
                if by.field_placement().is_some() {
                    return None;
                }
                let field = self.bind(TableName::Fields, by)?;
                let file = self.source_files.0.get(by.path.as_str())?;
                self.declared_field_type(file, field, &mut Work::new())
            })
        });
        let held = row.filter(|_| declared.is_some()).map(second_address);
        record_row(TableName::FieldTypes.into(), path, held, |state| {
            if let Some(declared) = &declared {
                state(declared.owner.file.path.as_str());
            }
        });
        declared.or_else(|| self.own_field(&super::test_build::normal(path)?))
    }
}
