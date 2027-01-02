//! Methods declared by the bounds of trait objects and opaque types.

use std::collections::BTreeSet;

use rift_syntax::{ByteRange, RustKeyword, RustStdName, RustSymbolKind};

use super::receivers::{Reference, subrange};
use super::references::split_top_level_on;
use super::stated_rows::Stated;
use super::value_types::Written;
use super::{File, Namespaces, TableName, Target, Work, same_declaration};

/// More than this many distinct supertraits leaves the call without an edge.
const SUPERTRAITS_MAX: usize = 1024;

fn bounds(written: &str) -> Option<(RustKeyword, &str)> {
    let mut written = written.trim();
    while let Some(inner) = written.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        if split_top_level_on(inner, b',')?.len() != 1 {
            return None;
        }
        written = inner.trim();
    }
    [RustKeyword::Dyn, RustKeyword::Impl]
        .into_iter()
        .find_map(|keyword| {
            written
                .strip_prefix(keyword.as_str())
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .map(|rest| (keyword, rest.trim()))
        })
}

pub(super) fn is_object_type(written: &str) -> bool {
    matches!(bounds(written), Some((RustKeyword::Dyn, _)))
}

#[derive(Clone, Copy)]
pub(super) enum BoundReceiver<'a> {
    Path,
    Method(Option<&'a [Reference]>),
}

pub(super) enum Bound<'source> {
    Trait(Target<'source>),
    Marker,
}

impl<'source> Namespaces<'source> {
    /// A named project trait takes precedence over a marker in the prelude.
    pub(super) fn method_bound(
        &self,
        file: &File<'source>,
        range: ByteRange,
        member: &str,
        work: &mut Work,
    ) -> Option<Bound<'source>> {
        if let Some(target) = self.edge_type_target(file, range, work) {
            return Some(Bound::Trait(target));
        }
        let markers = [RustStdName::Send, RustStdName::Sync, RustStdName::Unpin];
        if self.is_among(file, range, &markers, work) {
            return Some(Bound::Marker);
        }
        let super::receivers::UndeclaredType::Path(path) =
            self.undeclared_type(file, range, work)?
        else {
            return None;
        };
        let unrelated =
            |path: &[String]| super::pointer_methods::unrelated_standard_bound(path, member);
        (unrelated(&path) && self.keeps_prelude_name((file, range), unrelated, work))
            .then_some(Bound::Marker)
    }

    /// An implementation on a different known trait cannot supply this method.
    /// Ambiguous implementations and aliases without a resolved trait stay open.
    fn object_method_competes(
        &self,
        key: &str,
        owner: Target<'source>,
        member: &str,
        work: &mut Work,
    ) -> Option<bool> {
        let marker = [
            key.to_owned(),
            RustKeyword::Dyn.as_str().to_owned(),
            member.to_owned(),
        ];
        let method = match self.stated(TableName::Members, &marker) {
            Stated::Missing => return Some(false),
            Stated::Ambiguous => return Some(true),
            Stated::Declared(method) => method,
        };
        let file = self.source_files.naming(method)?;
        let range = super::inherent_member(file, method.symbol)?.type_path;
        let (_, written) = bounds(file.text(range)?)?;
        let principal = split_top_level_on(written, b'+')?.into_iter().next()?;
        let range = subrange(file, range, principal.trim())?;
        let target = self.edge_type_target(file, range, work)?;
        Some(!RustSymbolKind::Trait.matches(target.symbol.kind) || same_declaration(owner, target))
    }

    pub(super) fn has_written_trait_bounds((file, range): Written<'_, 'source>) -> bool {
        file.text(range).and_then(bounds).is_some()
    }

    /// One declaration reached through all named bounds, including their supertraits.
    pub(super) fn written_trait_method(
        &self,
        at: (&File<'source>, u64),
        (file, range): Written<'_, 'source>,
        member: &str,
        forms: &[Reference],
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let (kind, bounds) = bounds(file.text(range)?)?;
        let mut owners = Vec::new();
        for bound in split_top_level_on(bounds, b'+')? {
            let bound = bound.trim();
            if bound.starts_with('\'') {
                continue;
            }
            let bound = subrange(file, range, bound)?;
            let Bound::Trait(owner) = self.method_bound(file, bound, member, work)? else {
                continue;
            };
            let path = self.reader_path(at.0, at.1, owner)?;
            if kind == RustKeyword::Dyn
                && self.object_method_competes(path.first()?, owner, member, work)?
            {
                rift_tracing::warn!(
                    component = "analysis",
                    operation = "analysis.static_rust_traits",
                    "Left a Rust trait object call without an edge beside object implementations"
                );
                return None;
            }
            owners.push(owner);
        }
        self.trait_bound_method(at, owners, member, BoundReceiver::Method(Some(forms)), work)
    }

    /// Every visited trait is a declaration read by this file's pass. A change to a
    /// supertrait header therefore reopens its readers without reading unrelated files.
    pub(super) fn trait_bound_method(
        &self,
        at: (&File<'source>, u64),
        mut pending: Vec<Target<'source>>,
        member: &str,
        receiver: BoundReceiver<'_>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let mut seen = BTreeSet::new();
        let mut candidates = Vec::new();
        while let Some(owner) = pending.pop() {
            work.charge();
            if !RustSymbolKind::Trait.matches(owner.symbol.kind) || !self.available(owner) {
                return None;
            }
            if !seen.insert((owner.file.path.as_str(), owner.symbol.item_range)) {
                continue;
            }
            if seen.len() > SUPERTRAITS_MAX {
                let file = self.source_files.naming(owner)?;
                work.rust_owners.end_walk(file, "supertraits");
                return None;
            }
            let mut path = self.reader_path(at.0, at.1, owner)?;
            path.push(member.to_owned());
            if let Some(item) = self.member_at(&path) {
                if !self.available(item) {
                    return None;
                }
                // A same-named associated type cannot compete with a method.
                if let Some(method) = item.callable() {
                    let kind = super::self_kind(method)?;
                    if matches!(receiver, BoundReceiver::Path) || kind != super::SelfKind::Absent {
                        candidates.push((method, kind));
                    }
                }
            } else if self.has_member(&path) {
                return None;
            }
            let declaring = self.source_files.naming(owner)?;
            super::record_declaration(owner);
            for edge in declaring.heritage_from(owner.symbol.name_range?) {
                // Ask about every parent so a later declaration reopens this call.
                // An unresolved parent leaves the other declarations in contention.
                if let Some(Bound::Trait(parent)) =
                    self.method_bound(declaring, edge.target, member, work)
                {
                    pending.push(parent);
                }
            }
        }
        let [(only, _)] = candidates.as_slice() else {
            let BoundReceiver::Method(Some(references)) = receiver else {
                return None;
            };
            for removed in 0..=references.len() {
                let probed = &references[removed..];
                for borrow in [None, Some(Reference::Shared), Some(Reference::Unique)] {
                    let mut matching = candidates.iter().filter(|(_, kind)| {
                        super::reference_owners::form_references(*kind)
                            .is_some_and(|form| form.iter().eq(borrow.iter().chain(probed)))
                    });
                    if let Some((method, _)) = matching.next() {
                        return matching.next().is_none().then_some(*method);
                    }
                }
            }
            return None;
        };
        Some(*only)
    }
}
