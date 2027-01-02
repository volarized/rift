//! The types values are written with, behind aliases and behind `?`.
//!
//! A value written with a type alias has the members of the type the alias stands for. Where
//! that type is a parameter of the alias, it is the argument the alias is used with.
//! `value?` has the type the standard library gives the value inside `Result` or `Option`: the
//! first type argument, written with the function that returns the value or with the local that
//! holds it. A type alias of the package is followed to the type it stands for. A type behind
//! an alias of another package is not known.

use std::collections::{BTreeSet, HashMap};

use rift_syntax::{ByteRange, RustStdName, RustSymbolKind, StaticBindingKind, StaticRustUse};

use super::members::TypePlace;
use super::receiver_owners::{PreludeName, Receiver, receiver};
use super::receivers::{
    Reference, UndeclaredType, argument_ranges, arguments_after, split_references, subrange,
};
use super::reference_owners::VALUES_FOLLOWED_MAX;
use super::references::ReceiverOwner;
use super::{
    Around, Namespaces, ReadCrate, inner_value, is_type_binding, is_value_binding, path_segments,
    record_declaration, structural_owner,
};
use crate::static_resolution::external::RUST_RUNTIME_CRATES;
use crate::static_resolution::{Binding, File, Target, Work};

/// Most aliases and arguments one written type is followed through. An alias that uses another
/// one twice doubles the steps of that one, so a few lines can ask for any number of them.
const ALIASES_FOLLOWED_MAX: usize = 1 << 10;

/// Most imports of a file that are read to know that none gives a name of the standard
/// prelude, such as `Result`. Every `?` of the file reads them again.
pub(super) const IMPORTS_READ_MAX: usize = 1 << 10;

/// Most modules of a file whose imports are read for one glob import, each through a glob of
/// the one before it.
const MODULES_READ_MAX: usize = 8;

/// The standard types whose first type argument is what `?` gives.
const TRIED: [RustStdName; 3] = [
    RustStdName::Result,
    RustStdName::IoResult,
    RustStdName::Option,
];

/// A type where it is written.
pub(super) type Written<'index, 'source> = (&'index File<'source>, ByteRange);

/// Which operation follows a value's written type.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WrittenUse {
    Try,
    Method,
}

/// What a type names, with the crate its path ends in; `None` where no selected source
/// declares it.
type Named<'source> = Option<(Target<'source>, ReadCrate<'source>)>;

/// Only the declaration at a written range is independent of the alias
/// arguments that brought us there. Keep misses as well as declarations.
#[derive(Debug, Default)]
pub(super) struct WrittenTypes {
    terminals: HashMap<Receiver, Option<TypePlace>>,
    pointers: HashMap<Receiver, Option<RustStdName>>,
}

/// A type behind the aliases and references it is written with.
pub(super) struct Behind<'index, 'source> {
    pub(super) references: Vec<Reference>,
    /// Where the type itself is written.
    pub(super) written: Written<'index, 'source>,
    /// Its declaration; `None` where no selected source declares it.
    pub(super) named: Option<Target<'source>>,
}

/// A use of a type alias and the parameters the alias declares.
#[derive(Clone)]
struct AliasUse<'index, 'source> {
    /// Where the alias is written with its arguments; `None` where these are not known.
    used: Option<Written<'index, 'source>>,
    arguments: Vec<ByteRange>,
    declared: &'index File<'source>,
    parameters: Vec<ByteRange>,
}

/// A written type, with the uses of the aliases it is written in, the innermost last.
#[derive(Clone)]
pub(super) struct BehindAliases<'index, 'source> {
    pub(super) written: Written<'index, 'source>,
    aliases: Vec<AliasUse<'index, 'source>>,
    /// The places of these uses.
    open: BTreeSet<(&'index str, ByteRange)>,
}

fn place<'index>((file, range): Written<'index, '_>) -> (&'index str, ByteRange) {
    (file.document.path.as_str(), range)
}

impl<'index, 'source> BehindAliases<'index, 'source> {
    pub(super) const fn new(written: Written<'index, 'source>) -> Self {
        Self {
            written,
            aliases: Vec::new(),
            open: BTreeSet::new(),
        }
    }

    /// Goes on with the argument where the type is a parameter of the innermost alias, and
    /// tells whether it is one. `None` for a parameter whose argument is not known.
    pub(super) fn take_argument(&mut self, work: &mut Work) -> Option<bool> {
        let (file, range) = self.written;
        let name = file.text(range)?;
        let Some(alias) = self.aliases.last_mut() else {
            return Some(false);
        };
        let declared = alias.declared;
        if file.document.path != declared.document.path || alias.parameters.is_empty() {
            return Some(false);
        }
        let Binding::Found(binding) = file.binding(name, range.start, is_type_binding, work) else {
            return Some(false);
        };
        if binding.kind != StaticBindingKind::RustTypeParameter {
            return Some(false);
        }
        let Some(position) = alias
            .parameters
            .iter()
            .position(|parameter| parameter.encloses(binding.name))
        else {
            return Some(false);
        };
        let used = alias.used?;
        if let Some(&argument) = alias.arguments.get(position) {
            // The argument is written outside the alias.
            self.aliases.pop();
            self.open.remove(&place(used));
            self.written = (used.0, argument);
            return Some(true);
        }
        let parameter = alias.parameters[position];
        let (_, default) = declared.text(parameter)?.split_once('=')?;
        self.written = (declared, subrange(declared, parameter, default.trim())?);
        // A default names the parameters in front of its own alone.
        alias.parameters.truncate(position);
        Some(true)
    }

    /// Removes the references in front of the type and returns them.
    fn split_references(&mut self) -> Option<Vec<Reference>> {
        let (file, range) = self.written;
        let (references, named) = split_references(file.text(range)?);
        self.written = (file, subrange(file, range, named)?);
        Some(references)
    }

    /// Goes on with the type the alias stands for that the type names. `None` for an alias
    /// that is met again while it is followed, which stands for no type.
    fn enter(
        &mut self,
        (written, alias): (Written<'index, 'source>, AliasUse<'index, 'source>),
    ) -> Option<()> {
        let is_new = alias.used.is_none_or(|used| self.open.insert(place(used)));
        is_new.then_some(())?;
        self.aliases.push(alias);
        self.written = written;
        Some(())
    }

    fn take_first_argument(&mut self, work: &mut Work) -> Option<()> {
        let (file, range) = self.written;
        let arguments = argument_ranges(file, arguments_after(file, range, work)?)?;
        self.written = (file, *arguments.first()?);
        Some(())
    }

    /// Goes on with the element type of a slice or an array, and tells whether it is one.
    fn enter_elements(&mut self) -> bool {
        let (file, range) = self.written;
        let elements = file.text(range).and_then(element_type);
        let elements = elements.and_then(|elements| subrange(file, range, elements));
        if let Some(elements) = elements {
            self.written = (file, elements);
        }
        elements.is_some()
    }
}

impl<'source> Namespaces<'source> {
    /// The first package method reached through a resolved standard pointer type.
    pub(super) fn pointer_method(
        &self,
        file: &File<'source>,
        receiver: ByteRange,
        member: &str,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        let (written, tries) = self.written_type(file, receiver, WrittenUse::Method, work)?;
        let mut behind = BehindAliases::new(written);
        for _ in 1..tries {
            self.take_tried(&mut behind, work)?;
        }
        let mut crossed = false;
        for _ in 0..ALIASES_FOLLOWED_MAX {
            work.charge();
            let (references, named) = self.through_aliases(&mut behind, work)?;
            if let Some((owner, declared)) = named {
                if crossed && !structural_owner(owner) {
                    let site = if behind.written.0.document.path == file.document.path {
                        super::receivers::ArgumentSite::Owner(behind.written.1)
                    } else {
                        super::receivers::ArgumentSite::Unknown
                    };
                    return self
                        .method_at_references(
                            (file, receiver.start, site),
                            (owner, member),
                            &references,
                            work,
                        )
                        .map(|method| (method, declared));
                }
                // A wrapper's project methods already participated in the first lookup.
                let mut path = self.reader_path(file, receiver.start, owner)?;
                path.push(member.to_owned());
                if !self.methods_at(&path).is_empty() || !structural_owner(owner) {
                    return None;
                }
            }
            if Self::has_written_trait_bounds(behind.written) {
                let read = (!crossed).then(|| self.value_references(file, receiver, work));
                let forms = read
                    .as_ref()
                    .and_then(super::reference_owners::ValueReferences::known)
                    .unwrap_or(&references);
                return self
                    .written_trait_method(
                        (file, receiver.start),
                        behind.written,
                        member,
                        forms,
                        work,
                    )
                    .map(|method| (method, ReadCrate::reader(file)));
            }
            let pointer = self.pointer_kind(behind.written, work)?;
            behind.take_first_argument(work)?;
            let mut target_type = behind.clone();
            let (inner, named) = self.through_aliases(&mut target_type, work)?;
            let target = named.map(|(owner, _)| owner);
            let at = (file, receiver.start);
            if self.pointer_project_method(at, pointer, member, target, work) {
                return None;
            }
            if let Some((owner, ended)) = named
                && inner.is_empty()
                && !structural_owner(owner)
            {
                let site = if target_type.written.0.document.path == file.document.path {
                    super::receivers::ArgumentSite::Owner(target_type.written.1)
                } else {
                    super::receivers::ArgumentSite::Unknown
                };
                if let std::ops::ControlFlow::Break(method) = self.typed_pointer_method(
                    (file, receiver.start, site),
                    (owner, member),
                    pointer,
                    work,
                )? {
                    // A borrowed wrapper may have an earlier match of its own.
                    if !references.is_empty()
                        && self.pointer_standard_method(at, pointer, member, target, work)
                    {
                        return None;
                    }
                    return Some((method, ended));
                }
            }
            if !boxed_object_clone(pointer, member, &inner, target_type.written)?
                && self.pointer_standard_method(
                    (file, receiver.start),
                    pointer,
                    member,
                    target,
                    work,
                )
            {
                return None;
            }
            crossed = true;
        }
        work.rust_owners.end_walk(file, "pointer types");
        None
    }

    /// Resolve the wrapper once. A glob must name the same pointer as the written path.
    pub(super) fn pointer_kind(
        &self,
        (file, range): Written<'_, 'source>,
        work: &mut Work,
    ) -> Option<RustStdName> {
        let key = receiver(file, range);
        if let Some(&known) = work.rust_owners.types.pointers.get(&key) {
            return known;
        }
        let pointer = self.read_pointer_kind((file, range), work);
        work.rust_owners.types.pointers.insert(key, pointer);
        pointer
    }

    fn read_pointer_kind(
        &self,
        (file, range): Written<'_, 'source>,
        work: &mut Work,
    ) -> Option<RustStdName> {
        let UndeclaredType::Path(path) = self.undeclared_type(file, range, work)? else {
            return None;
        };
        let pointer = [
            RustStdName::BoxPath,
            RustStdName::RcPath,
            RustStdName::ArcPath,
        ]
        .into_iter()
        .find(|name| is_standard_path(&path, name.as_str()))?;
        self.keeps_prelude_name((file, range), |given| given == path, work)
            .then_some(pointer)
    }

    /// The owner of `tried?`.
    pub(super) fn tried_owner(
        &self,
        file: &File<'source>,
        tried: ByteRange,
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        let ((owner, ended), _) = self.tried_value(file, tried, work)?;
        (!structural_owner(owner)).then_some(ReceiverOwner::Target(owner, ended))
    }

    pub(super) fn tried_value(
        &self,
        file: &File<'source>,
        tried: ByteRange,
        work: &mut Work,
    ) -> Option<((Target<'source>, ReadCrate<'source>), Vec<Reference>)> {
        let (written, count) = self.written_type(file, tried, WrittenUse::Try, work)?;
        let mut taken = BehindAliases::new(written);
        for _ in 0..count {
            self.take_tried(&mut taken, work)?;
        }
        let (references, named) = self.through_aliases(&mut taken, work)?;
        Some((named?, references))
    }

    pub(super) fn element_type_at<'index>(
        &'index self,
        written: Written<'index, 'source>,
        among: &[RustStdName],
        work: &mut Work,
    ) -> Option<(Written<'index, 'source>, Vec<Reference>, Named<'source>)> {
        let mut behind = BehindAliases::new(written);
        behind.split_references()?;
        if !behind.enter_elements() {
            let (_, found) = self.through_aliases(&mut behind, work)?;
            if !behind.enter_elements() {
                found.is_none().then_some(())?;
                self.take_first(&mut behind, among, work)?;
            }
        }
        let (references, named) = self.through_aliases(&mut behind, work)?;
        Some((behind.written, references, named))
    }

    /// The owner of the items of a container whose type is written at `written`: a slice, an
    /// array, or one of the standard types `among`, behind any references.
    pub(super) fn item_owner(
        &self,
        written: Written<'_, 'source>,
        among: &[RustStdName],
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        let (owner, ended) = self.element_type_at(written, among, work)?.2?;
        (!structural_owner(owner)).then_some(ReceiverOwner::Target(owner, ended))
    }

    /// The type whose members a value of the type `owner` has in the crate `declared`: where
    /// `owner` is a type alias, the type it stands for at the place it is `written`. An alias
    /// of a built-in type or of a type no selected source declares stands for no known one,
    /// and so does an alias of itself, and an alias of a parameter whose argument is not
    /// known.
    pub(super) fn behind_alias<'index>(
        &'index self,
        (owner, declared): (Target<'source>, ReadCrate<'source>),
        written: impl FnOnce(&mut Work) -> Option<Written<'index, 'source>>,
        work: &mut Work,
    ) -> Option<(Target<'source>, ReadCrate<'source>)> {
        if !RustSymbolKind::TypeAlias.matches(owner.symbol.kind) {
            return Some((owner, declared));
        }
        if !self.is_read_in_own_crate(declared, owner) {
            return None;
        }
        let used = written(work);
        let (written, alias) = self.alias_use(owner, used, work)?;
        let mut behind = BehindAliases::new(written);
        behind.enter((written, alias))?;
        let found = self.through_aliases(&mut behind, work)?.1?;
        // The references in front of a built-in type choose its methods, and the ones an
        // alias writes are not known where the value is.
        (!structural_owner(found.0)).then_some(found)
    }

    /// The type written at `written`, through every alias, with the references in front of it.
    pub(super) fn type_behind<'index>(
        &'index self,
        written: Written<'index, 'source>,
        work: &mut Work,
    ) -> Option<Behind<'index, 'source>> {
        let mut behind = BehindAliases::new(written);
        let (references, named) = self.through_aliases(&mut behind, work)?;
        Some(Behind {
            references,
            written: behind.written,
            named: named.map(|(target, _)| target),
        })
    }

    /// The generic arguments of the type written at `written` behind its aliases, each where
    /// it is written: `Pair<u16, u8>` for `Swapped<u8, u16>` where `Swapped<A, B>` stands
    /// for `Pair<B, A>`.
    pub(super) fn arguments_behind<'index>(
        &'index self,
        written: Written<'index, 'source>,
        work: &mut Work,
    ) -> Option<Vec<Written<'index, 'source>>> {
        let mut behind = BehindAliases::new(written);
        self.through_aliases(&mut behind, work)?;
        let (file, range) = behind.written;
        let arguments = argument_ranges(file, arguments_after(file, range, work)?)?;
        let mut taken = Vec::with_capacity(arguments.len());
        for argument in arguments {
            let mut argument = BehindAliases {
                written: (file, argument),
                ..behind.clone()
            };
            // Each step leaves an alias or one of its parameters behind.
            while argument.take_argument(work)? {}
            let (declared, written) = argument.written;
            let text = declared.text(written)?;
            let mut words = text
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|word| !word.is_empty());
            if !argument.aliases.is_empty()
                && words.any(|word| {
                    let Some(range) = subrange(declared, written, word) else {
                        return true;
                    };
                    let Binding::Found(binding) =
                        declared.binding(word, range.start, is_type_binding, work)
                    else {
                        return false;
                    };
                    binding.kind == StaticBindingKind::RustTypeParameter
                        && argument.aliases.iter().any(|alias| {
                            alias.declared.document.path == declared.document.path
                                && alias
                                    .parameters
                                    .iter()
                                    .any(|parameter| parameter.encloses(binding.name))
                        })
                })
            {
                work.rust_owners.end_walk(declared, "alias arguments");
                return None;
            }
            taken.push(argument.written);
        }
        Some(taken)
    }

    /// Reuse a terminal type without replaying its path lookup. An alias
    /// parameter still needs the substitution at this use, even when its
    /// declaration was previously read without arguments.
    fn through_aliases<'index>(
        &'index self,
        behind: &mut BehindAliases<'index, 'source>,
        work: &mut Work,
    ) -> Option<(Vec<Reference>, Named<'source>)> {
        let (file, range) = behind.written;
        if behind
            .aliases
            .last()
            .is_none_or(|alias| alias.parameters.is_empty())
            && let Some(place) = work.rust_owners.types.terminals.get(&receiver(file, range))
        {
            let named = match place {
                Some(place) => {
                    let bound = place.bind(self.sources())?;
                    Some((bound.owner, bound.ended?))
                }
                None => None,
            };
            return Some((behind.split_references()?, named));
        }
        self.follow_aliases(behind, work)
    }

    /// Follows `behind` to the type that is no alias and no parameter of one. Returns the
    /// references on the way to it and what it names. `None` where one of the aliases is not
    /// known.
    fn follow_aliases<'index>(
        &'index self,
        behind: &mut BehindAliases<'index, 'source>,
        work: &mut Work,
    ) -> Option<(Vec<Reference>, Named<'source>)> {
        #[cfg(test)]
        {
            use super::call_admission_tests::ALIAS_WALKS;
            ALIAS_WALKS.set(ALIAS_WALKS.get() + 1);
        }
        let mut references = Vec::new();
        for _ in 0..ALIASES_FOLLOWED_MAX {
            work.charge();
            let original = behind.written;
            references.extend(behind.split_references()?);
            if behind.take_argument(work)? {
                continue;
            }
            let (file, range) = behind.written;
            let found = self.edge_type_target_in_crate(file, range, work);
            let Some((alias, declared)) =
                found.filter(|(target, _)| RustSymbolKind::TypeAlias.matches(target.symbol.kind))
            else {
                let place = found.and_then(|(target, declared)| {
                    TypePlace::capture((target, Some(declared)), self.sources())
                });
                if place.is_some() || found.is_none() {
                    work.rust_owners
                        .types
                        .terminals
                        .insert(receiver(original.0, original.1), place);
                }
                return Some((references, found));
            };
            if !self.is_read_in_own_crate(declared, alias) {
                return None;
            }
            behind.enter(self.alias_use(alias, Some(behind.written), work)?)?;
        }
        work.rust_owners.end_walk(behind.written.0, "aliases");
        None
    }

    /// Keep the aliases enclosing a field until its pattern selects a parameter.
    pub(super) fn pattern_references<'index>(
        &'index self,
        behind: &mut BehindAliases<'index, 'source>,
        work: &mut Work,
    ) -> Option<Vec<Reference>> {
        Some(self.through_aliases(behind, work)?.0)
    }

    /// Like an alias, a constructor declares its parameters in one file and
    /// receives its arguments where the matching value's type is written.
    pub(super) fn enter_constructor<'index>(
        &'index self,
        behind: &mut BehindAliases<'index, 'source>,
        mut owner: Target<'source>,
        work: &mut Work,
    ) -> Option<()> {
        let declared = self.source_files.naming(owner)?;
        if RustSymbolKind::Variant.matches(owner.symbol.kind) {
            owner = declared.qualified_target(owner.symbol.container.as_deref()?)?;
            self.source_files.naming(owner)?;
        }
        let parameters = arguments_after(declared, owner.symbol.name_range?, work)
            .and_then(|range| argument_ranges(declared, range))
            .unwrap_or_default();
        // A nongeneric constructor also starts a scope. Its fields
        // cannot refer to a type parameter of the enclosing pattern.
        let (file, range) = behind.written;
        let arguments = file
            .facts
            .rust_generics(range)
            .map(<[ByteRange]>::to_vec)
            .or_else(|| {
                arguments_after(file, range, work).and_then(|range| argument_ranges(file, range))
            })
            .unwrap_or_default();
        behind.aliases.push(AliasUse {
            used: Some(behind.written),
            arguments,
            declared,
            parameters,
        });
        Some(())
    }

    /// The type `alias` stands for, with its use at `used`.
    fn alias_use<'index>(
        &'index self,
        alias: Target<'source>,
        used: Option<Written<'index, 'source>>,
        work: &mut Work,
    ) -> Option<(Written<'index, 'source>, AliasUse<'index, 'source>)> {
        let written = self.declared_type(alias)?;
        let mut listed = |(file, range): Written<'index, 'source>| {
            arguments_after(file, range, work)
                .and_then(|arguments| argument_ranges(file, arguments))
                .unwrap_or_default()
        };
        let declared = written.0;
        let parameters = listed((declared, alias.symbol.name_range?));
        let arguments = used.map(&mut listed).unwrap_or_default();
        let alias = AliasUse {
            used,
            arguments,
            declared,
            parameters,
        };
        Some((written, alias))
    }

    /// The type of a value used as an operator argument, after each `?`.
    pub(super) fn operand_type<'index>(
        &'index self,
        file: &'index File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> Option<Written<'index, 'source>> {
        let (written, tries) = self.written_type(file, value, WrittenUse::Method, work)?;
        let mut behind = BehindAliases::new(written);
        for _ in 1..tries {
            self.take_tried(&mut behind, work)?;
        }
        Some(behind.written)
    }

    /// The type written for the value behind every `?` of `tried?`, and their number.
    fn written_type<'index>(
        &'index self,
        file: &'index File<'source>,
        mut value: ByteRange,
        purpose: WrittenUse,
        work: &mut Work,
    ) -> Option<(Written<'index, 'source>, usize)> {
        let mut tries = 1;
        for _ in 0..VALUES_FOLLOWED_MAX {
            work.charge();
            let call = self.initializer(file, value);
            if !matches!(call, rift_syntax::StaticCallMatch::Missing) {
                let (callable, declared) = self.call_in_crate(file, call.unique()?, work)?;
                return Some((self.written_return(declared, callable)?, tries));
            }
            if let Some((around, inner)) = inner_value(file, value) {
                match around {
                    Around::Reference(_) if purpose == WrittenUse::Try => return None,
                    Around::Reference(_) | Around::Parentheses => {}
                    Around::Try => tries += 1,
                }
                value = inner;
                continue;
            }
            if purpose == WrittenUse::Method
                && let Some(written) = self.field_annotation(file, value, work)
            {
                return Some((written, tries));
            }
            let name = file.text(value)?;
            let Binding::Found(binding) = file.binding(name, value.start, is_value_binding, work)
            else {
                return None;
            };
            match binding.kind {
                StaticBindingKind::RustReceiver { type_path } => {
                    return Some(((file, type_path), tries));
                }
                StaticBindingKind::RustValue { initializer, .. } => value = initializer,
                StaticBindingKind::Shadow => {
                    return Some((self.pattern_type(file, binding, work)?.written, tries));
                }
                _ => return None,
            }
        }
        work.rust_owners.end_walk(file, "values");
        None
    }

    /// The type `callable` returns, where it is written; `None` where it is read in another
    /// crate than its file's own for a value that names it in the crate `declared`.
    pub(super) fn written_return(
        &self,
        declared: ReadCrate<'source>,
        callable: Target<'source>,
    ) -> Option<Written<'_, 'source>> {
        self.is_read_in_own_crate(declared, callable)
            .then(|| self.declared_type(callable))
            .flatten()
    }

    /// The type the field `field` of `owner` is declared with, where it is written. `None`
    /// where it is read in another crate than its file's own for a value that names it in the
    /// crate `declared`, for a generic `owner`, whose parameters the type can name, and for a
    /// type that is no path or a reference to one.
    pub(super) fn written_field(
        &self,
        declared: ReadCrate<'source>,
        (owner, field): (Target<'source>, Target<'source>),
        work: &mut Work,
    ) -> Option<Written<'_, 'source>> {
        if !self.is_read_in_own_crate(declared, field) {
            return None;
        }
        record_declaration(owner);
        let (file, range) = self.field_type_text(field)?;
        if owner.file.path != field.file.path
            || arguments_after(file, owner.symbol.name_range?, work).is_some()
        {
            return None;
        }
        let (_, named) = split_references(file.text(range)?);
        let is_path =
            named.starts_with(|first: char| first.is_alphabetic() || matches!(first, '_' | ':'));
        is_path
            .then(|| subrange(file, range, named))
            .flatten()
            .map(|named| (file, named))
    }

    /// The type written after the name of the field `field`.
    pub(super) fn field_type_text(&self, field: Target<'source>) -> Option<Written<'_, 'source>> {
        let file = self.source_files.naming(field)?;
        let after = ByteRange {
            start: field.symbol.name_range?.end,
            end: field.symbol.item_range.end,
        };
        let written = file.text(after)?.trim_start().strip_prefix(':')?;
        Some((file, subrange(file, after, written.trim())?))
    }

    /// The type a callable returns or an alias stands for, where it is written.
    pub(super) fn declared_type(&self, target: Target<'source>) -> Option<Written<'_, 'source>> {
        let file = self.source_files.naming(target)?;
        let name = target.symbol.name_range?;
        let written = file.declared_types.get(&name).copied().flatten()?;
        Some((file, written))
    }

    /// Goes on with what `?` takes out of a value of the type `behind`.
    fn take_tried<'index>(
        &'index self,
        behind: &mut BehindAliases<'index, 'source>,
        work: &mut Work,
    ) -> Option<()> {
        let (references, found) = self.through_aliases(behind, work)?;
        if found.is_some() || !references.is_empty() {
            return None;
        }
        self.take_first(behind, &TRIED, work)
    }

    /// Goes on with the first type argument of `behind`, where that is one of the standard
    /// types `among`.
    fn take_first<'index>(
        &'index self,
        behind: &mut BehindAliases<'index, 'source>,
        among: &[RustStdName],
        work: &mut Work,
    ) -> Option<()> {
        let (file, range) = behind.written;
        if !self.is_among(file, range, among, work) {
            return None;
        }
        behind.take_first_argument(work)
    }

    /// Whether the type at `range`, which no selected source declares, is one of `among`.
    pub(super) fn is_among(
        &self,
        file: &File<'source>,
        range: ByteRange,
        among: &[RustStdName],
        work: &mut Work,
    ) -> bool {
        let is_one = |path: &[String]| {
            let mut among = among.iter();
            among.any(|name| is_standard_path(path, name.as_str()))
        };
        let Some(UndeclaredType::Path(path)) = self.undeclared_type(file, range, work) else {
            return false;
        };
        is_one(&path) && self.keeps_prelude_name((file, range), is_one, work)
    }

    /// Whether no glob import gives the name at `range` in front of the standard prelude,
    /// but for a path that `accepts` holds for.
    pub(super) fn keeps_prelude_name(
        &self,
        (file, range): Written<'_, 'source>,
        accepts: impl Fn(&[String]) -> bool,
        work: &mut Work,
    ) -> bool {
        let position = range.start;
        let Some(parts) = file
            .text(range)
            .and_then(|written| path_segments(written, work))
        else {
            return false;
        };
        let [name] = parts.as_slice() else {
            return true;
        };
        let Some(scope) = self.module_scope(file, position, work) else {
            return false;
        };
        let inner = work.rust_owners.import_scope(file, scope, position);
        let test = file.admission_at(position).test_only();
        let known = work
            .rust_owners
            .prelude_name(file, scope, inner, test, name);
        let answer = known.unwrap_or_else(|| {
            let answer = self.read_prelude_name(file, position, name, work);
            work.rust_owners
                .keep_prelude_name(file, scope, inner, test, name, answer.clone());
            answer
        });
        match answer {
            PreludeName::Clear => true,
            PreludeName::Path(path) => accepts(&path),
            PreludeName::Unknown => false,
        }
    }

    fn read_prelude_name(
        &self,
        file: &File<'source>,
        position: u64,
        name: &str,
        work: &mut Work,
    ) -> PreludeName {
        // An item under a condition also has the name, but no row of the module.
        if file.named(name).any(|symbol| {
            type_name(symbol)
                && file.visible_from(symbol.item_range, position)
                && !file.inactive(symbol.item_range)
        }) {
            return PreludeName::Unknown;
        }
        let imported = file.binding(name, position, is_type_binding, work);
        if matches!(imported, Binding::Found(_)) {
            return PreludeName::Clear;
        }
        let module = self.module(file, position, work);
        let imports = file
            .facts
            .rust_uses()
            .iter()
            .filter(|import| {
                import.scope.contains(position)
                    && !file.conditional(import.range)
                    && file.visible_from(import.range, position)
                    && self
                        .module(file, import.range.start, &mut Work::new())
                        .zip(module)
                        .is_some_and(|(path, module)| super::test_build::same_module(path, module))
            })
            .collect::<Vec<_>>();
        if imports.len() > IMPORTS_READ_MAX {
            work.rust_owners.end_walk(file, "imports");
            return PreludeName::Unknown;
        }
        let mut gives = |file: &File<'source>, import: &StaticRustUse, work: &mut Work| {
            // Which names a glob of the standard library has is not known here.
            let binding = file.rust_imports().binding(import.range);
            let bound = binding.and_then(|binding| file.text(binding.name));
            if import.glob {
                return true;
            }
            if bound.is_some_and(|bound| bound != name) {
                return false;
            }
            let Some(path) = self.import_path(file, import.range, work) else {
                return true;
            };
            // Re-exporting a function does not import a type of that name.
            self.lookup(
                file,
                import.range.start,
                &path,
                super::Namespace::Type,
                work,
            )
            .is_some()
                || self
                    .lookup(
                        file,
                        import.range.start,
                        &path,
                        super::Namespace::Value,
                        work,
                    )
                    .is_none()
        };
        let mut globs = imports.iter().filter(|import| import.glob);
        let can_give = globs.any(|import| {
            import.scope.contains(position)
                && self.glob_can_give(file, position, import, name, &mut gives, work)
        });
        if !can_give {
            return PreludeName::Clear;
        }
        match self.glob_type(file, position, name, work) {
            Some(UndeclaredType::Path(path)) => PreludeName::Path(path),
            _ => PreludeName::Unknown,
        }
    }

    fn glob_source<'index>(
        &'index self,
        file: &'index File<'source>,
        module: &[String],
    ) -> Option<&'index File<'source>> {
        if self.has_module(file, module) {
            return Some(file);
        }
        let other = self.glob_module_file(module)?;
        self.has_module(other, module).then_some(other)
    }

    /// Whether the glob `import` can give what `gives` tells of an import. It is asked for
    /// each import of a selected module, including a module in another source file.
    /// Runtime modules without selected source remain unknown.
    pub(super) fn glob_can_give(
        &self,
        file: &File<'source>,
        position: u64,
        import: &StaticRustUse,
        name: &str,
        gives: &mut dyn FnMut(&File<'source>, &StaticRustUse, &mut Work) -> bool,
        work: &mut Work,
    ) -> bool {
        let mut read = BTreeSet::new();
        let test = file.admission_at(position).test_only();
        let visible = |file: &File<'source>, range: ByteRange| {
            let item = file.admission_at(range.start);
            if test {
                item.test != Some(false)
            } else {
                item.normal != Some(false)
            }
        };
        let Some(reader) = self.module(file, position, work) else {
            return true;
        };
        let mut open = vec![(file, import)];
        while let Some((file, import)) = open.pop() {
            if is_of_runtime(file, import) {
                if gives(file, import, work) {
                    return true;
                }
                continue;
            }
            let Some(mut module) = self.import_path(file, import.range, work) else {
                return true;
            };
            if test {
                super::test_build::in_test(&mut module);
            }
            if self
                .lookup(
                    file,
                    import.range.start,
                    &module,
                    super::Namespace::Type,
                    work,
                )
                .is_some_and(|target| RustSymbolKind::Enum.matches(target.symbol.kind))
            {
                continue;
            }
            let Some(module_file) = self.glob_source(file, &module) else {
                return true;
            };
            let Some(paths) = self.file_module_paths(module_file) else {
                return true;
            };
            let base = if test { &paths.test_base } else { &paths.base };
            let Some(inline) = module.strip_prefix(base.as_slice()) else {
                return true;
            };
            let qualified = inline
                .iter()
                .map(String::as_str)
                .chain([name])
                .collect::<Vec<_>>()
                .join("::");
            if module_file.named(&qualified).any(|symbol| {
                type_name(symbol)
                    && visible(module_file, symbol.item_range)
                    && super::namespace_visible(reader, &module, symbol.visibility.as_deref())
            }) {
                return true;
            }
            if read.contains(&module) {
                continue;
            }
            if read.len() >= MODULES_READ_MAX {
                work.rust_owners.end_walk(file, "glob imports");
                return true;
            }
            if module_file.facts.rust_uses().len() > IMPORTS_READ_MAX {
                work.rust_owners.end_walk(module_file, "imports");
                return true;
            }
            for import in module_file.facts.rust_uses() {
                work.charge();
                if !visible(module_file, import.range)
                    || !super::namespace_visible(
                        reader,
                        &module,
                        import.visibility.and_then(|range| module_file.text(range)),
                    )
                    || !self
                        .module(module_file, import.range.start, work)
                        .is_some_and(|path| super::test_build::same_module(path, &module))
                {
                    continue;
                }
                if import.glob {
                    open.push((module_file, import));
                } else if gives(module_file, import, work) {
                    return true;
                }
            }
            read.insert(module);
        }
        false
    }

    /// The source selected at a module base, with missing and changed rows recorded.
    pub(super) fn glob_module_file(&self, module: &[String]) -> Option<&File<'source>> {
        let row = self.stated.row(super::TableName::Bases, module);
        super::super::replay::lookups::record_row(
            super::TableName::Bases.into(),
            module,
            row.map(super::stated_rows::address),
            |state| {
                for by in row.into_iter().flat_map(|(_, by)| by.as_slice()) {
                    state(by.path.as_str());
                }
            },
        );
        if let Some((_, by)) = row {
            let by = by.named()?;
            return self.source_files.names(by.path.as_str());
        }
        if let Some(plain) = super::test_build::normal(module)
            && let Some(file) = self.glob_module_file(&plain)
        {
            return Some(file);
        }
        let target = self.item(super::TableName::Types, module).target()?;
        (RustSymbolKind::Module.matches(target.symbol.kind) && target.symbol.body_range.is_some())
            .then(|| self.source_files.names(target.file.path.as_str()))
            .flatten()
    }

    /// Whether the items of `module` are written in `file`.
    fn has_module(&self, file: &File<'source>, module: &[String]) -> bool {
        self.file_module_paths(file).is_some_and(|modules| {
            let mut inline = modules.inline.iter();
            super::test_build::same_module(&modules.base, module)
                || inline.any(|inline| super::test_build::same_module(&inline.path, module))
        })
    }
}

fn boxed_object_clone(
    pointer: RustStdName,
    member: &str,
    inner: &[Reference],
    written: Written<'_, '_>,
) -> Option<bool> {
    // Clone requires Sized. An unsized trait object cannot satisfy
    // the target obligation for Box's Clone implementation.
    Some(
        pointer == RustStdName::BoxPath
            && inner.is_empty()
            && matches!(
                rift_syntax::RustPointerMethod::parse(member),
                Some(
                    rift_syntax::RustPointerMethod::Clone
                        | rift_syntax::RustPointerMethod::CloneFrom
                        | rift_syntax::RustPointerMethod::CloneInto
                        | rift_syntax::RustPointerMethod::ToOwned
                )
            )
            && super::trait_objects::is_object_type(written.0.text(written.1)?),
    )
}

fn type_name(symbol: &rift_syntax::SyntaxSymbol) -> bool {
    symbol
        .kinds
        .contains(&rift_protocol::read::SymbolKind::Type)
        || RustSymbolKind::Module.matches(symbol.kind)
}

/// Whether `path` is the one of `below` in the standard library.
pub(super) fn is_standard_path(path: &[String], below: &str) -> bool {
    path.split_first().is_some_and(|(root, rest)| {
        RustStdName::Std.matches(root) && rest.iter().map(String::as_str).eq(below.split("::"))
    })
}

/// Whether the glob import takes the names of a module of the standard library.
fn is_of_runtime(file: &File<'_>, import: &StaticRustUse) -> bool {
    let first = import.path.first().and_then(|first| file.text(*first));
    let root = first.and_then(|first| first.split("::").next());
    root.is_some_and(|root| RUST_RUNTIME_CRATES.contains(&root.trim()))
}

/// The type of the elements in the written type `[T]` or `[T; N]`.
fn element_type(written: &str) -> Option<&str> {
    let inner = written.trim().strip_prefix('[')?.strip_suffix(']')?;
    let mut depth = 0_usize;
    for (at, byte) in inner.bytes().enumerate() {
        match byte {
            b'[' | b'(' | b'<' | b'{' => depth += 1,
            b']' | b')' | b'>' | b'}' => depth = depth.saturating_sub(1),
            b';' if depth == 0 => return Some(inner.get(..at)?.trim()),
            _ => {}
        }
    }
    Some(inner.trim())
}
