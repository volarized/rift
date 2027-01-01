//! Which methods a value takes: those of its type, or those of a reference to that type.
//!
//! `impl Read for &Item` gives its methods to values of `&Item` and not to those of `Item`.
//! The compiler looks for a method at the type of the value, then at each type that one
//! dereferences to. At each it takes a method whose `self` has the type itself, then one
//! whose `self` is `&` and then `&mut` of it. Where a type and a reference to it both have a
//! method of one name, the references in front of the type of the value decide.

use std::collections::BTreeMap;

use rift_syntax::{
    ByteRange, RustKeyword, RustStdName, RustSymbolKind, StaticBinding, StaticBindingKind,
    StaticCall, StaticCallMatch, StaticCallee,
};

use super::receivers::{ArgumentSite, CallPlace, Reference, split_references, subrange};
use super::references::ReceiverOwner;
use super::trait_scope::{Visible, settled};
use super::value_types::Written;
use super::{
    Around, DeclarationKey, Method, Namespaces, SelfKind, TableName, declaration_key, inner_value,
    is_value_binding, receiver_form,
};
use crate::static_resolution::{Binding, File, Target, Work};

/// Most values one receiver is followed through: the locals of a body, each initialized with
/// the one before it, and what is written around them. Every receiver of a body can follow
/// all its locals, so without a limit the work of a file grows with their product.
pub(super) const VALUES_FOLLOWED_MAX: usize = 1 << 10;

/// Most paths with implementations for a reference to one type. Every method call on a value
/// of the type looks at each of them. They are the modules that write such implementations,
/// two for each.
const OWNERS_MAX: usize = 64;

/// The owners `&T` and `&mut T` of each type `T`, by the path their methods lie at. The
/// implementations of one module share a path.
pub(super) type OwnersByPath<'source> =
    BTreeMap<DeclarationKey<'source>, BTreeMap<Vec<String>, Target<'source>>>;

/// The references in front of the type of a value, as far as they are read.
#[derive(Default)]
pub(super) struct ValueReferences {
    /// The outermost first.
    references: Vec<Reference>,
    /// Whether they follow from more values, each read inside the one before, than one read
    /// takes in.
    is_cut: bool,
    /// How many of them stand in front of the outermost `.clone()`. A clone of a reference is
    /// a value of the type or another reference, depending on what implements `Clone`.
    cloned_at: Option<usize>,
    /// Whether every one is read.
    is_settled: bool,
    /// Whether the value is declared with a type no selected source declares, such as
    /// `Box<Item>`, which has the methods of `Item` too.
    is_held: bool,
    branches: Option<ByteRange>,
}

impl ValueReferences {
    /// The references, where all of them are known.
    pub(super) fn known(&self) -> Option<&[Reference]> {
        let is_cloned = self.cloned_at.is_some_and(|at| at != self.references.len());
        (self.is_settled && !is_cloned).then_some(self.references.as_slice())
    }

    /// The references, where all of them are known and stand in front of the type itself.
    pub(super) fn before_type(&self) -> Option<&[Reference]> {
        self.known().filter(|_| !self.is_held)
    }
}

/// Where the reading of a value goes on.
enum Step {
    Next(ByteRange),
    Settled,
}

/// A method that a value of a type, or of a reference to it, can take.
struct Choice<'source> {
    visible: Visible<'source>,
    /// The references its `self` has in front of the type; `None` where it takes another
    /// type, such as `self: Box<Self>`.
    form: Option<Vec<Reference>>,
}

impl<'source> Namespaces<'source> {
    /// The method `member` that a value of the type `owner`, or of a reference to it, takes.
    ///
    /// The references in front of the type of the value choose among the methods of `owner`,
    /// `&owner` and `&mut owner` whose `self` differs. Where these references are not known,
    /// such a choice has no answer.
    pub(super) fn nominal_method(
        &self,
        file: &File<'source>,
        (receiver, site): (Option<ByteRange>, ArgumentSite),
        position: u64,
        (owner, member): (Target<'source>, &str),
        work: &mut Work,
    ) -> Option<Target<'source>> {
        // The members of a trait belong to no implementation.
        let is_trait = RustSymbolKind::Trait.matches(owner.symbol.kind);
        let Some(receiver) = receiver.filter(|_| !is_trait) else {
            return self.inherent_method(file, position, (owner, member), site, work);
        };
        let at = (file, position, site);
        // A typed self binding names the implementation owner. Probe its written
        // wrapper before looking for methods of the pointee.
        if file
            .text(receiver)
            .is_some_and(|text| RustKeyword::SelfValue.matches(text))
            && let Some(method) = file.enclosing_callable(receiver)
            && let Some(pointer) = self.typed_pointer(method, work)
            && let std::ops::ControlFlow::Break(selected) =
                self.typed_pointer_method(at, (owner, member), pointer, work)?
        {
            return Some(selected);
        }
        let choices = self.method_choices(at, (owner, member), work)?;
        // Inherent methods of one type differ in its arguments, not in its references.
        let is_free_of_references = choices.iter().all(|choice| choice.visible.is_inherent)
            || choices
                .windows(2)
                .all(|pair| pair[0].form.is_some() && pair[0].form == pair[1].form);
        let read = (!is_free_of_references).then(|| {
            let mut read = self.value_references(file, receiver, work);
            if let Some(value) = read.branches
                && choices
                    .iter()
                    .any(|choice| choice.visible.method.is_default())
                && let Some(branches) = file.facts.rust_branch_values(value)
            {
                let mut values = branches
                    .iter()
                    .map(|branch| self.value_references(file, *branch, work));
                if let Some(first) = values.next()
                    && let Some(form) = first.before_type()
                    && let Some(joined) = values.try_fold(form.to_vec(), |mut joined, other| {
                        let next = other.before_type()?;
                        if joined != next {
                            let (first, rest) = joined.split_first_mut()?;
                            let (_, tail) = next.split_first()?;
                            if rest != tail {
                                return None;
                            }
                            *first = Reference::Shared;
                        }
                        Some(joined)
                    })
                {
                    read.references.extend(joined);
                    read.is_settled = true;
                }
            }
            read
        });
        // Such a value takes the method of its type, as one without references does.
        if read.as_ref().is_some_and(|read| read.is_cut) {
            return self.inherent_method(file, position, (owner, member), site, work);
        }
        let method = settled(
            &choices,
            |choice| &choice.visible,
            |choices| match &read {
                None => {
                    let visible = choices.iter().map(|choice| choice.visible);
                    self.selected_method(at, &visible.collect::<Vec<_>>(), work)
                }
                Some(read) => self.taken_method(at, read.known()?, choices, work),
            },
        )?;
        self.reached(file, position, method, work)
    }

    /// Selects at a dereferenced type, whose references follow from its written target.
    pub(super) fn method_at_references(
        &self,
        at: CallPlace<'_, 'source>,
        owner: (Target<'source>, &str),
        references: &[Reference],
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let choices = self.method_choices(at, owner, work)?;
        let chosen = settled(
            &choices,
            |choice| &choice.visible,
            |choices| self.taken_method(at, references, choices, work),
        )?;
        self.reached(at.0, at.1, chosen, work)
    }

    fn method_choices(
        &self,
        at: CallPlace<'_, 'source>,
        owner: (Target<'source>, &str),
        work: &mut Work,
    ) -> Option<Vec<Choice<'source>>> {
        let mut choices = self.own_methods(at, owner, work)?;
        choices.extend(self.reference_methods(at, owner, work)?);
        super::trait_scope::leave_out_open_defaults(&mut choices, |choice| {
            Some((choice.visible.is_known, choice.visible.method))
        });
        Some(choices)
    }

    /// The method of `choices` that comes first for a value with `references` in front of
    /// its type.
    fn taken_method(
        &self,
        at: CallPlace<'_, 'source>,
        references: &[Reference],
        choices: &[&Choice<'source>],
        work: &mut Work,
    ) -> Option<Method<'source>> {
        if choices.iter().any(|choice| choice.form.is_none()) {
            return None;
        }
        for removed in 0..=references.len() {
            let probed = &references[removed..];
            for borrowed in [None, Some(Reference::Shared), Some(Reference::Unique)] {
                let has_form = |choice: &&&Choice<'source>| {
                    let form = choice.form.iter().flatten();
                    form.eq(borrowed.iter().chain(probed))
                };
                let found = choices.iter().filter(has_form);
                let found = found.map(|choice| choice.visible).collect::<Vec<_>>();
                if !found.is_empty() {
                    return self.selected_method(at, &found, work);
                }
            }
        }
        None
    }

    /// Takes in the implementation owners of the references to each type.
    pub(super) fn set_reference_owners(&mut self, owners: OwnersByPath<'source>) {
        let rows = owners.into_iter();
        let rows = rows.map(|(referent, held)| (referent, held.into_values().collect()));
        self.reference_owners.set_rows(rows.collect());
    }

    /// The methods `member` of the implementations for a reference to `owner`. `None` for
    /// more than [`OWNERS_MAX`] of them that a call at `at` can take.
    fn reference_methods(
        &self,
        at: CallPlace<'_, 'source>,
        (owner, member): (Target<'source>, &str),
        work: &mut Work,
    ) -> Option<Vec<Choice<'source>>> {
        let mut found = Vec::new();
        for other in self.owners_of_references(owner) {
            work.charge();
            let Some(mut path) = self.reader_path(at.0, at.1, *other) else {
                continue;
            };
            path.push(member.to_owned());
            let (written, _) = split_references(&other.symbol.name);
            for visible in self.visible_methods(at, self.candidate_methods(at, &path)?, work)? {
                found.extend(self.choice(visible, &written, work));
                if found.len() > OWNERS_MAX {
                    work.rust_owners.end_walk(at.0, "reference methods");
                    return None;
                }
            }
        }
        Some(found)
    }

    /// The implementation owners of the references to `owner`.
    fn owners_of_references(&self, owner: Target<'source>) -> &[Target<'source>] {
        let key = declaration_key(owner.file.path.as_str(), owner.symbol);
        let others = self.reference_owners.get(&key);
        others.map_or(&[], Vec::as_slice)
    }

    /// The methods `member` of the implementations for `owner` itself behind `references`,
    /// not those a value of that type also reaches.
    pub(super) fn methods_of_type(
        &self,
        (owner, member): (Target<'source>, &str),
        references: &[Reference],
        work: &mut Work,
    ) -> Option<Vec<Method<'source>>> {
        let mut places = Vec::new();
        if references.is_empty() {
            places.push(self.key_path(owner)?);
        } else {
            for other in self.owners_of_references(owner) {
                work.charge();
                if split_references(&other.symbol.name).0 == references {
                    places.push(self.key_path(*other)?);
                }
            }
        }
        let methods = places.into_iter().flat_map(|mut path| {
            path.push(member.to_owned());
            self.methods_at(&path)
        });
        Some(methods.collect())
    }

    /// How `method` takes its receiver.
    fn written_self(&self, method: Target<'source>, work: &mut Work) -> Option<SelfKind> {
        // A generated method has no authored receiver binding to inspect.
        if method.symbol.is_rust_macro_method() {
            return None;
        }
        let file = self.source_files.of(method)?;
        let item = method.symbol.item_range;
        let is_own = |binding: &StaticBinding| {
            matches!(binding.kind, StaticBindingKind::RustReceiver { .. })
                && item.encloses(binding.scope)
        };
        let name = RustKeyword::SelfValue.as_str();
        match file.binding_where(name, item.end.checked_sub(1)?, is_own, work) {
            Binding::Found(binding) => receiver_form(file.document.source, binding),
            Binding::Missing => Some(SelfKind::Absent),
            Binding::Blocked => None,
        }
    }

    /// Methods on the pointee whose explicit receiver is the wrapper itself.
    /// No match permits autoderef. Ambiguity at this probe stops the search.
    pub(super) fn typed_pointer_method(
        &self,
        at: CallPlace<'_, 'source>,
        (owner, member): (Target<'source>, &str),
        pointer: RustStdName,
        work: &mut Work,
    ) -> Option<std::ops::ControlFlow<Target<'source>>> {
        let mut path = self.reader_path(at.0, at.1, owner)?;
        path.push(member.to_owned());
        let mut candidates = self.visible_methods(at, self.candidate_methods(at, &path)?, work)?;
        candidates
            .retain(|candidate| self.typed_pointer(candidate.method.target, work) == Some(pointer));
        if candidates.is_empty() {
            return Some(std::ops::ControlFlow::Continue(()));
        }
        if candidates.iter().any(|candidate| !candidate.is_known) {
            return None;
        }
        let method = self.selected_method(at, &candidates, work)?;
        Some(std::ops::ControlFlow::Break(
            self.reached(at.0, at.1, method, work)?,
        ))
    }

    fn typed_pointer(&self, method: Target<'source>, work: &mut Work) -> Option<RustStdName> {
        let file = self.source_files.of(method)?;
        let item = method.symbol.item_range;
        let Binding::Found(binding) = file.binding_where(
            RustKeyword::SelfValue.as_str(),
            item.end.checked_sub(1)?,
            |binding| {
                matches!(binding.kind, StaticBindingKind::RustReceiver { .. })
                    && item.encloses(binding.scope)
            },
            work,
        ) else {
            return None;
        };
        let tail = ByteRange {
            start: binding.name.end,
            end: item.end,
        };
        let written = file
            .text(tail)?
            .trim_start()
            .strip_prefix(':')?
            .split([',', ')'])
            .next()?
            .trim();
        let (wrapper, arg) = written.strip_suffix('>')?.split_once('<')?;
        if !RustKeyword::SelfType.matches(arg.trim()) {
            return None;
        }
        let range = subrange(file, tail, wrapper.trim())?;
        self.pointer_kind((file, range), work)
    }

    /// The methods `member` of `owner` itself.
    fn own_methods(
        &self,
        at: CallPlace<'_, 'source>,
        (owner, member): (Target<'source>, &str),
        work: &mut Work,
    ) -> Option<Vec<Choice<'source>>> {
        let mut path = self.reader_path(at.0, at.1, owner)?;
        path.push(member.to_owned());
        let methods = self.visible_methods(at, self.candidate_methods(at, &path)?, work)?;
        let methods = methods.into_iter();
        let methods = methods.filter_map(|visible| self.choice(visible, &[], work));
        Some(methods.collect())
    }

    /// `visible` with the references its `self` has in front of the type its implementation
    /// is for behind `written` ones. `None` for a function without `self`, which no value
    /// takes.
    fn choice(
        &self,
        visible: Visible<'source>,
        written: &[Reference],
        work: &mut Work,
    ) -> Option<Choice<'source>> {
        let kind = self.written_self(visible.method.target, work);
        if kind == Some(SelfKind::Absent)
            || (kind == Some(SelfKind::Other)
                && (visible.method.is_default()
                    || self.typed_pointer(visible.method.target, work).is_some()))
        {
            return None;
        }
        let form = kind.and_then(form_references).map(|mut form| {
            form.extend(written.iter().copied());
            form
        });
        Some(Choice { visible, form })
    }

    /// Reads the references in front of the type of the value at `value`, whose owner is
    /// known: those written with it and with the values it comes from, then those of the
    /// type it is declared with.
    pub(super) fn value_references(
        &self,
        file: &File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> ValueReferences {
        if !work.rust_owners.enter_references() {
            return ValueReferences::default();
        }
        let mut read = self.followed_references(file, value, work);
        if work.rust_owners.leave_references() {
            read.is_cut = true;
            read.is_settled = false;
        }
        read
    }

    fn followed_references(
        &self,
        file: &File<'source>,
        mut value: ByteRange,
        work: &mut Work,
    ) -> ValueReferences {
        let mut read = ValueReferences::default();
        for _ in 0..VALUES_FOLLOWED_MAX {
            work.charge();
            match self.value_step(file, value, &mut read, work) {
                Some(Step::Next(next)) => value = next,
                Some(Step::Settled) => {
                    read.is_settled = true;
                    return read;
                }
                None => return read,
            }
        }
        work.rust_owners.end_walk(file, "values");
        read
    }

    fn value_step(
        &self,
        file: &File<'source>,
        value: ByteRange,
        read: &mut ValueReferences,
        work: &mut Work,
    ) -> Option<Step> {
        let call = self.initializer(file, value);
        if !matches!(call, StaticCallMatch::Missing) {
            return self.called_step(file, call.unique()?, read, work);
        }
        if let Some(operation) = super::operators::operation_at(file, value) {
            let (_, references) = self.operation_result(file, operation, work)?;
            read.references.extend(references);
            return Some(Step::Settled);
        }
        if file.facts.rust_branch_values(value).is_some() {
            read.branches = Some(value);
            return None;
        }
        if let Some((around, inner)) = inner_value(file, value) {
            match around {
                Around::Reference(reference) => read.references.push(reference),
                Around::Parentheses => {}
                Around::Try => {
                    let (_, references) = self.tried_value(file, inner, work)?;
                    read.references.extend(references);
                    return Some(Step::Settled);
                }
            }
            return Some(Step::Next(inner));
        }
        let name = file.text(value)?.trim();
        if name.contains('.') {
            return self.field_step(file, value, read, work);
        }
        match file.binding(name, value.start, is_value_binding, work) {
            Binding::Found(binding) => match binding.kind {
                StaticBindingKind::RustValue { initializer, .. } => Some(Step::Next(initializer)),
                StaticBindingKind::Shadow => {
                    let selected = self.pattern_type(file, binding, work)?;
                    read.references.extend(selected.references);
                    read.is_held = self.type_behind(selected.written, work)?.named.is_none();
                    Some(Step::Settled)
                }
                StaticBindingKind::RustReceiver { type_path } => {
                    self.bound_step((file, type_path), binding, read, work)
                }
                StaticBindingKind::Local | StaticBindingKind::RustUse { .. } => self
                    .unit_value_owner(file, value, work)
                    .map(|_| Step::Settled),
                _ => None,
            },
            Binding::Missing => self
                .unit_value_owner(file, value, work)
                .map(|_| Step::Settled),
            Binding::Blocked => None,
        }
    }

    /// The references a call returns.
    fn called_step(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        read: &mut ValueReferences,
        work: &mut Work,
    ) -> Option<Step> {
        if let StaticCallee::Member { receiver, .. } = call.callee
            && self.cloned_owner(file, call, work).is_some()
        {
            let at = read.references.len();
            read.cloned_at.get_or_insert(at);
            return Some(Step::Next(receiver));
        }
        let resolved = self.call_in_crate(file, call, work);
        if resolved.is_none()
            && let StaticCallee::Member { receiver, member } = call.callee
            && rift_syntax::RustStdName::Unwrap.matches(file.text(member)?)
        {
            let (_, references) = self.tried_value(file, receiver, work)?;
            read.references.extend(references);
            return Some(Step::Settled);
        }
        let (callable, declared) = resolved?;
        if RustSymbolKind::Struct.matches(callable.symbol.kind) {
            return Some(Step::Settled);
        }
        let (declaring, written) = self.written_return(declared, callable)?;
        let signature = declaring.text(ByteRange {
            start: callable.symbol.name_range?.end,
            end: written.start,
        })?;
        let (_, before) = signature.rsplit_once("->")?;
        self.type_step((declaring, written), before, read, work)
    }

    /// The references of the type a field is declared with.
    fn field_step(
        &self,
        file: &File<'source>,
        value: ByteRange,
        read: &mut ValueReferences,
        work: &mut Work,
    ) -> Option<Step> {
        let written = self.field_annotation(file, value, work)?;
        self.type_step(written, "", read, work)
    }

    pub(super) fn field_annotation<'index>(
        &'index self,
        file: &'index File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> Option<Written<'index, 'source>> {
        let (_, member) = file.text(value)?.rsplit_once('.')?;
        if member.trim().starts_with(|c: char| c.is_ascii_digit()) {
            return self.numbered_field_type(file, value, work);
        }
        self.field_type_text(self.field_read(file, value, work)?)
    }

    /// The field that `value` reads; `None` where its type is read in another crate than
    /// its file's own.
    pub(super) fn field_read(
        &self,
        file: &File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let (receiver, member) = file.text(value)?.rsplit_once('.')?;
        let receiver = subrange(file, value, receiver)?;
        let ReceiverOwner::Target(owner, declared) = self.receiver_owner(file, receiver, work)?
        else {
            return None;
        };
        let mut path = self.key_path(self.field_owner(owner))?;
        path.push(member.trim().to_owned());
        let field = self.stated(TableName::Fields, &path).target()?;
        self.is_read_in_own_crate(declared, field).then_some(field)
    }

    /// The references of the type a parameter or a local is declared with.
    fn bound_step(
        &self,
        (file, type_path): Written<'_, 'source>,
        binding: &StaticBinding,
        read: &mut ValueReferences,
        work: &mut Work,
    ) -> Option<Step> {
        if RustKeyword::SelfValue.matches(file.text(binding.name)?) {
            let form = receiver_form(file.document.source, binding)?;
            read.references.extend(form_references(form)?);
            return Some(Step::Settled);
        }
        let before = file.text(ByteRange {
            start: binding.name.end,
            end: type_path.start,
        })?;
        let before = before.trim_start();
        // `let item = Item { .. }` has the type of the struct expression.
        if before
            .strip_prefix('=')
            .is_some_and(|rest| rest.trim().is_empty())
        {
            return Some(Step::Settled);
        }
        self.type_step((file, type_path), before.strip_prefix(':')?, read, work)
    }

    /// Takes in the references written `before` a type and those of the type, through every
    /// alias it is written with.
    fn type_step(
        &self,
        written: Written<'_, 'source>,
        before: &str,
        read: &mut ValueReferences,
        work: &mut Work,
    ) -> Option<Step> {
        let (references, rest) = split_references(before);
        rest.is_empty().then_some(())?;
        read.references.extend(references);
        let behind = self.type_behind(written, work)?;
        read.references.extend(behind.references);
        read.is_held = behind.named.is_none();
        Some(Step::Settled)
    }
}

/// The references a receiver has in front of `Self`; `None` for one of another type, such as
/// `self: Box<Self>`.
pub(super) fn form_references(form: SelfKind) -> Option<Vec<Reference>> {
    match form {
        SelfKind::Value => Some(Vec::new()),
        SelfKind::Shared => Some(vec![Reference::Shared]),
        SelfKind::Unique => Some(vec![Reference::Unique]),
        SelfKind::Other | SelfKind::Absent => None,
    }
}
