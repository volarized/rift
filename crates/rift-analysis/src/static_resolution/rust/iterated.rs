//! The items that methods of the standard iterators pass to a closure.
//!
//! In `items.iter().for_each(|item| ..)` the parameter has the type of the items of `items`,
//! or a reference to it. The chain is followed from the closure back to the container, through
//! the methods of [`RustIteratorMethod`] alone, and the type of the container has to be one of
//! the standard library.

use rift_syntax::{
    ByteRange, RustIteratorMethod, RustKeyword, RustStdName, StaticBinding, StaticBindingKind,
    StaticCall, StaticCallMatch, StaticCallee,
};

use super::receivers::{split_references, subrange};
use super::reference_owners::VALUES_FOLLOWED_MAX;
use super::references::ReceiverOwner;
use super::value_types::Written;
use super::{Around, Namespaces, inner_value, is_value_binding};
use crate::static_resolution::{Binding, File, Work};

/// The standard types whose first type argument is the type of their items, beside slices
/// and arrays.
const CONTAINERS: [RustStdName; 4] = [
    RustStdName::Vec,
    RustStdName::HashSet,
    RustStdName::BTreeSet,
    RustStdName::Option,
];

/// Most traits with a method of one name that are looked for in the scope of a call.
const TRAITS_READ_MAX: usize = 64;

impl<'source> Namespaces<'source> {
    /// The owner of the parameter `binding` of the closure that `call`, a call of no project
    /// method, takes as its only argument.
    pub(super) fn iterated_owner(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        (arguments, binding): (&[ByteRange], &StaticBinding),
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        // The method may only have no target yet, since its receiver waits for its owner.
        if work.rust_owners.waits() {
            return None;
        }
        let [closure] = arguments else {
            return None;
        };
        if !is_whole_parameter(file, *closure, binding.name) {
            return None;
        }
        let (method, receiver) = self.iterator_method(file, call, work)?;
        method.gives_items().then_some(())?;
        let (container, is_iterated) = self.iterated_value(file, receiver, work)?;
        let written = self.written_container(file, container, work)?;
        if is_iterated {
            return self.item_owner(written, &CONTAINERS, work);
        }
        // `Option` and arrays have a `map` of their own, and `Option` a `filter`.
        [RustIteratorMethod::Map, RustIteratorMethod::Filter]
            .contains(&method)
            .then(|| self.item_owner(written, &[RustStdName::Option], work))
            .flatten()
    }

    /// The method `call` names and its receiver, where it is one of the standard library: no
    /// trait of the project in scope declares a method of that name.
    fn iterator_method(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<(RustIteratorMethod, ByteRange)> {
        let StaticCallee::Member { receiver, member } = call.callee else {
            return None;
        };
        let method = RustIteratorMethod::parse(file.text(member)?)?;
        let is_of_project = self.is_in_scope(file, member.start, method, work);
        (!is_of_project).then_some((method, receiver))
    }

    /// Whether an applicable project trait is visible in the caller's module.
    fn is_in_scope(
        &self,
        file: &File<'source>,
        position: u64,
        method: RustIteratorMethod,
        work: &mut Work,
    ) -> bool {
        let Some(traits) = self.iterator_traits.get(&method.as_str().to_owned()) else {
            return false;
        };
        let mut visible = 0;
        for &declared in traits {
            match self.trait_in_scope(file, position, declared, work) {
                Some(false) => continue,
                None => return true,
                Some(true) => visible += 1,
            }
            if visible > TRAITS_READ_MAX {
                work.rust_owners.end_walk(file, "traits");
                return true;
            }
        }
        visible != 0
    }

    /// The container behind the iterator at `value`, and whether an iterator is made of it.
    fn iterated_value(
        &self,
        file: &File<'source>,
        mut value: ByteRange,
        work: &mut Work,
    ) -> Option<(ByteRange, bool)> {
        let mut is_iterated = false;
        for _ in 0..VALUES_FOLLOWED_MAX {
            work.charge();
            let call = self.initializer(file, value);
            if !matches!(call, StaticCallMatch::Missing) {
                let call = call.unique()?;
                let Some((method, receiver)) = self.iterator_method(file, call, work) else {
                    return Some((value, is_iterated));
                };
                if method.iterates() {
                    is_iterated = true;
                } else if !method.keeps_items() {
                    return None;
                }
                value = receiver;
                continue;
            }
            if let Some((around, inner)) = inner_value(file, value) {
                if matches!(around, Around::Try) {
                    return None;
                }
                value = inner;
                continue;
            }
            let binding = file.binding(file.text(value)?, value.start, is_value_binding, work);
            match binding {
                Binding::Found(StaticBinding {
                    kind: StaticBindingKind::RustValue { initializer, .. },
                    ..
                }) => value = *initializer,
                _ => return Some((value, is_iterated)),
            }
        }
        work.rust_owners.end_walk(file, "values");
        None
    }

    /// Where the type of the container at `value` is written.
    fn written_container<'index>(
        &'index self,
        file: &'index File<'source>,
        value: ByteRange,
        work: &mut Work,
    ) -> Option<Written<'index, 'source>> {
        let call = self.initializer(file, value);
        if !matches!(call, StaticCallMatch::Missing) {
            let (callable, declared) = self.call_in_crate(file, call.unique()?, work)?;
            return self.written_return(declared, callable);
        }
        let name = file.text(value)?;
        if name.contains('.') {
            return self.field_type_text(self.field_read(file, value, work)?);
        }
        let Binding::Found(binding) = file.binding(name, value.start, is_value_binding, work)
        else {
            return None;
        };
        match binding.kind {
            StaticBindingKind::RustReceiver { type_path } => Some((file, type_path)),
            // A slice or an array has no path that names it.
            StaticBindingKind::Shadow => Some((file, annotated_list(file, binding)?)),
            _ => None,
        }
    }
}

/// Whether the closure has the one parameter `name`, and not a part of a pattern: `|name|`,
/// `|mut name|` or `|&name|`.
fn is_whole_parameter(file: &File<'_>, closure: ByteRange, name: ByteRange) -> bool {
    let before = file.text(ByteRange {
        start: closure.start,
        end: name.start,
    });
    let after = file.text(ByteRange {
        start: name.end,
        end: closure.end,
    });
    let before = before.and_then(|before| before.split_once('|'));
    let is_plain = before.is_some_and(|(_, before)| {
        let mut words = before.split(|part: char| part.is_whitespace() || part == '&');
        words.all(|word| word.is_empty() || RustKeyword::Mut.matches(word))
    });
    is_plain && after.is_some_and(|after| after.trim_start().starts_with('|'))
}

/// The slice or array type written after the name of `binding`.
fn annotated_list(file: &File<'_>, binding: &StaticBinding) -> Option<ByteRange> {
    let after = ByteRange {
        start: binding.name.end,
        end: binding.scope.end,
    };
    let annotated = file.text(after)?.trim_start().strip_prefix(':')?;
    let (_, list) = split_references(annotated);
    let mut depth = 0_usize;
    for (at, byte) in list.bytes().enumerate() {
        match byte {
            b'[' => depth += 1,
            b']' => depth = depth.checked_sub(1)?,
            _ => {}
        }
        if depth == 0 {
            // Any other type ends here at once, in front of its first bracket.
            return (at > 0)
                .then(|| subrange(file, after, list.get(..=at)?))
                .flatten();
        }
    }
    None
}
