//! Pointer methods that precede the methods of the dereferenced type.

use rift_syntax::{
    ByteRange, RustAttribute, RustPointerMethod as Member, RustStandardDerive, RustStdName,
};

use super::receivers::UndeclaredType;
use super::references::source_text;
use super::value_types::{IMPORTS_READ_MAX, is_standard_path};
use super::{Namespaces, Target, Work, record_declarations, trait_name};
use crate::static_resolution::File;

/// The three ways a standard trait's pointer method is admitted.
enum PointerMethodGroup {
    Always,
    TargetTrait(StandardTrait),
    ImportedTrait(StandardTrait),
}

#[derive(Clone, Copy)]
enum StandardTrait {
    Clone,
    PartialEq,
    Ord,
    PartialOrd,
    Display,
    Iterator,
    DoubleEndedIterator,
    Borrow,
    BorrowMut,
    Deref,
    Hash,
    Format,
    Any,
}

impl StandardTrait {
    const fn path(self) -> &'static str {
        match self {
            Self::Clone => "clone::Clone",
            Self::PartialEq => "cmp::PartialEq",
            Self::Ord => "cmp::Ord",
            Self::PartialOrd => "cmp::PartialOrd",
            Self::Display => "fmt::Display",
            Self::Iterator => "iter::Iterator",
            Self::DoubleEndedIterator => "iter::DoubleEndedIterator",
            Self::Borrow => "borrow::Borrow",
            Self::BorrowMut => "borrow::BorrowMut",
            Self::Deref => "ops::Deref",
            Self::Hash => "hash::Hash",
            Self::Format => "fmt::Debug",
            Self::Any => "any::Any",
        }
    }

    const fn required(self) -> Member {
        match self {
            Self::Clone => Member::Clone,
            Self::PartialEq => Member::Eq,
            Self::Ord => Member::Cmp,
            Self::PartialOrd => Member::PartialCmp,
            Self::Display | Self::Format => Member::Fmt,
            Self::Iterator => Member::Next,
            Self::DoubleEndedIterator => Member::NextBack,
            Self::Borrow => Member::Borrow,
            Self::BorrowMut => Member::BorrowMut,
            Self::Deref => Member::Deref,
            Self::Hash => Member::Hash,
            Self::Any => Member::TypeId,
        }
    }
}

/// A standard bound without the requested member cannot compete. Keep
/// unlisted traits open, including traits with unlisted supertrait methods.
pub(super) fn unrelated_standard_bound(path: &[String], name: &str) -> bool {
    use StandardTrait as T;
    let member = Member::parse(name);
    [
        T::Format,
        T::Display,
        T::Clone,
        T::PartialEq,
        T::PartialOrd,
        T::Borrow,
        T::BorrowMut,
        T::Deref,
        T::Hash,
        T::Any,
    ]
    .into_iter()
    .any(|bound| {
        if !is_standard_path(path, bound.path()) || member == Some(bound.required()) {
            return false;
        }
        match bound {
            T::Clone => member != Some(Member::CloneFrom),
            T::PartialEq => member != Some(Member::Ne),
            T::PartialOrd => !matches!(
                member,
                Some(Member::Eq | Member::Ne | Member::Lt | Member::Le | Member::Gt | Member::Ge)
            ),
            T::BorrowMut => member != Some(Member::Borrow),
            _ => true,
        }
    })
}

fn group(pointer: RustStdName, member: Member) -> PointerMethodGroup {
    use PointerMethodGroup::{Always, ImportedTrait, TargetTrait};
    use StandardTrait as T;
    match member {
        Member::Clone if pointer == RustStdName::BoxPath => TargetTrait(T::Clone),
        Member::AsRef | Member::Into | Member::TryInto | Member::Clone => Always,
        Member::AsMut if pointer == RustStdName::BoxPath => Always,
        Member::ToOwned | Member::CloneFrom | Member::CloneInto
            if pointer != RustStdName::BoxPath =>
        {
            Always
        }
        Member::ToOwned | Member::CloneFrom | Member::CloneInto => TargetTrait(T::Clone),
        Member::Eq | Member::Ne => TargetTrait(T::PartialEq),
        Member::Cmp => TargetTrait(T::Ord),
        Member::PartialCmp | Member::Lt | Member::Le | Member::Gt | Member::Ge => {
            TargetTrait(T::PartialOrd)
        }
        Member::ToString => TargetTrait(T::Display),
        Member::Borrow => ImportedTrait(T::Borrow),
        Member::BorrowMut => ImportedTrait(T::BorrowMut),
        Member::Deref => ImportedTrait(T::Deref),
        Member::Hash => ImportedTrait(T::Hash),
        Member::Fmt => ImportedTrait(T::Format),
        Member::TypeId => ImportedTrait(T::Any),
        Member::NextBack
        | Member::NthBack
        | Member::Rfold
        | Member::TryRfold
        | Member::AdvanceBackBy
        | Member::Rposition
        | Member::Rev => TargetTrait(T::DoubleEndedIterator),
        // `ExactSizeIterator` leaves no method to write, so `len` follows its supertrait.
        _ => TargetTrait(T::Iterator),
    }
}

fn pointer_group(pointer: RustStdName, member: &str) -> Option<PointerMethodGroup> {
    if super::receivers::standard_pointer_method(pointer, member) {
        return Some(PointerMethodGroup::Always);
    }
    let member = Member::parse(member)?;
    if member == Member::AsMut && pointer != RustStdName::BoxPath {
        return None;
    }
    Some(group(pointer, member))
}

impl<'source> Namespaces<'source> {
    /// An unknown target cannot exclude an implementation of a standard trait.
    pub(super) fn pointer_standard_method(
        &self,
        at: (&File<'source>, u64),
        pointer: RustStdName,
        member: &str,
        target: Option<Target<'source>>,
        work: &mut Work,
    ) -> bool {
        let Some(group) = pointer_group(pointer, member) else {
            return false;
        };
        match group {
            PointerMethodGroup::Always => true,
            PointerMethodGroup::TargetTrait(trait_) => target.is_none_or(|target| {
                self.pointer_target_trait(at, target, trait_, work)
                    || matches!(
                        trait_,
                        StandardTrait::PartialEq | StandardTrait::Ord | StandardTrait::PartialOrd
                    ) && self.pointer_target_trait(at, target, StandardTrait::Iterator, work)
            }),
            PointerMethodGroup::ImportedTrait(trait_) => {
                self.pointer_imported_trait(at, trait_, work)
            }
        }
    }

    fn pointer_target_trait(
        &self,
        at: (&File<'source>, u64),
        target: Target<'source>,
        trait_: StandardTrait,
        work: &mut Work,
    ) -> bool {
        // A derive that is not known can write any trait that has a standard derive. One of
        // an iterator has the name of its trait.
        let has_standard_derive = !matches!(
            trait_,
            StandardTrait::Iterator | StandardTrait::DoubleEndedIterator
        );
        if derives(target, trait_, has_standard_derive) {
            return true;
        }
        let Some(mut path) = self.reader_path(at.0, at.1, target) else {
            return true;
        };
        path.push(trait_.required().as_str().to_owned());
        self.methods_at(&path).into_iter().any(|method| {
            let Some(declared) = self.method_file(method) else {
                return true;
            };
            let Some(mut implementations) = self.implemented_traits(&method) else {
                return true;
            };
            implementations.any(
                |edge| match self.undeclared_type(declared, edge.target, work) {
                    Some(UndeclaredType::Path(path)) => is_standard_path(&path, trait_.path()),
                    _ => true,
                },
            )
        })
    }

    fn pointer_imported_trait(
        &self,
        (file, position): (&File<'source>, u64),
        trait_: StandardTrait,
        work: &mut Work,
    ) -> bool {
        let mut count = 0;
        for import in file.facts.rust_uses().iter().filter(|import| {
            import.scope.contains(position) && file.visible_from(import.range, position)
        }) {
            count += 1;
            if count > IMPORTS_READ_MAX {
                work.rust_owners.end_walk(file, "imports");
                return true;
            }
            if import.glob || file.conditional(import.range) {
                return true;
            }
            let Some(parts) = file.use_parts(import.range, work) else {
                return true;
            };
            let parts = parts.iter().map(String::as_str).collect::<Vec<_>>();
            let Some(path) = self.spelled_parts(file, import.range.start, &parts, false, work)
            else {
                return true;
            };
            let mut path = path;
            if path.first().is_some_and(|root| {
                matches!(
                    RustStdName::parse(root),
                    Some(RustStdName::Std | RustStdName::Core | RustStdName::Alloc)
                )
            }) {
                RustStdName::STD.clone_into(&mut path[0]);
            }
            if is_standard_path(&path, trait_.path())
                || matches!(trait_, StandardTrait::Format)
                    && is_standard_path(&path, StandardTrait::Display.path())
            {
                return true;
            }
        }
        false
    }
}

/// Whether an attribute of the type derives `trait_`. A derive that is not read, or is no
/// standard one, counts where `unknown` holds.
fn derives(target: Target<'_>, trait_: StandardTrait, unknown: bool) -> bool {
    record_declarations(target.file.path.as_str());
    let range = ByteRange {
        start: target.symbol.range.start,
        end: target.symbol.item_range.start,
    };
    let Some(attributes) = source_text(target.file.source, range) else {
        return unknown;
    };
    attributes
        .split(RustAttribute::DERIVE)
        .skip(1)
        .any(|written| {
            let Some((names, _)) = written
                .trim_start()
                .strip_prefix('(')
                .and_then(|s| s.split_once(')'))
            else {
                return unknown;
            };
            let mut names = names.split(',').map(str::trim);
            names.any(|name| {
                let is_unknown = !name.is_empty() && RustStandardDerive::parse(name).is_none();
                trait_name(name) == trait_name(trait_.path()) || unknown && is_unknown
            })
        })
}

#[cfg(test)]
mod tests {
    use super::{PointerMethodGroup, pointer_group};
    use rift_syntax::RustStdName;

    #[test]
    fn standard_pointer_inherent_and_clone_methods_have_priority() {
        for pointer in [
            RustStdName::BoxPath,
            RustStdName::RcPath,
            RustStdName::ArcPath,
        ] {
            assert_eq!(
                matches!(
                    pointer_group(pointer, "clone"),
                    Some(PointerMethodGroup::Always)
                ),
                pointer != RustStdName::BoxPath
            );
            for member in ["downcast", "assume_init"] {
                assert!(matches!(
                    pointer_group(pointer, member),
                    Some(PointerMethodGroup::Always)
                ));
            }
        }
    }
}
