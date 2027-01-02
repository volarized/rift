//! What the text of one Rust file gives the steps that go through every Rust file: the bounds
//! of its type parameters and the reference types it writes implementations for. A file that
//! did not change takes them over from the earlier publication, so these steps read the lookup
//! tables of few files after an edit.

use std::collections::BTreeMap;
use std::sync::Arc;

use rift_protocol::read::SymbolKind;
use rift_syntax::{
    ByteRange, RustIteratorMethod, RustKeyword, RustSymbolKind, StaticBindingKind,
    StaticInherentImpl, SyntaxSymbol,
};

use super::{Binding, File, Target, Work, deref, is_type_binding, structural_owner};

/// An implementation for `&T` or `&mut T`.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ReferenceOwner {
    /// The place of the owner among the declarations of the file.
    pub(super) ordinal: usize,
    /// Where the path of `T` is written.
    pub(super) referent: ByteRange,
}

/// The headers of the declarations in one Rust file, read from this file alone.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::static_resolution) struct FileHeaders {
    /// The name of a type parameter with a type it is bound by, for each bound.
    pub(super) bounds: Box<[(ByteRange, ByteRange)]>,
    pub(super) reference_owners: Box<[ReferenceOwner]>,
    /// The methods of the traits in the file that have the name of one of an iterator, each
    /// with the place of the trait among the declarations.
    pub(super) iterator_methods: Box<[(RustIteratorMethod, usize)]>,
    /// Whether an implementation of `Deref` or `DerefMut` can be in the file.
    pub(super) has_deref: bool,
    /// The work of reading these, which an update counts as a complete build does.
    pub(super) used: usize,
}

impl FileHeaders {
    /// `None` when a place the facts name is not in the text.
    fn of(file: &File<'_>) -> Option<Self> {
        let mut work = Work::new();
        let mut bounds = Vec::new();
        for &(name, bound) in file.facts.declared_types() {
            if file
                .target_at(name)
                .is_some_and(|target| target.symbol.kinds.contains(&SymbolKind::Callable))
                || file.conditional(name)
            {
                continue;
            }
            work.charge();
            let written = file.text(name)?;
            if let Binding::Found(parameter) =
                file.binding(written, name.start, is_type_binding, &mut work)
                && parameter.kind == StaticBindingKind::RustTypeParameter
            {
                bounds.push((parameter.name, bound));
            }
        }
        let has_deref = !deref::trait_headers(file, &mut work)?.is_empty();
        let mut reference_owners = Vec::new();
        for implementation in file.facts.inherent_impls() {
            work.charge();
            reference_owners.extend(ReferenceOwner::of(file, implementation));
        }
        Some(Self {
            bounds: bounds.into(),
            reference_owners: reference_owners.into(),
            iterator_methods: iterator_methods(file.document.facts.symbols()),
            has_deref,
            used: work.used,
        })
    }

    /// Whether the steps look up a type that the file writes in one of these headers. They
    /// read the tables of the file for it.
    pub(in crate::static_resolution) fn names_types(&self) -> bool {
        self.has_deref || !self.reference_owners.is_empty()
    }

    /// The bytes a publication is charged for the headers of one file.
    pub(in crate::static_resolution) fn bytes(&self) -> usize {
        size_of::<Self>()
            .saturating_add(size_of_val(self.bounds.as_ref()))
            .saturating_add(size_of_val(self.reference_owners.as_ref()))
            .saturating_add(size_of_val(self.iterator_methods.as_ref()))
    }
}

fn iterator_methods(symbols: &[SyntaxSymbol]) -> Box<[(RustIteratorMethod, usize)]> {
    let traits = symbols.iter().enumerate();
    let traits = traits.filter(|(_, symbol)| RustSymbolKind::Trait.matches(symbol.kind));
    let traits = traits.map(|(ordinal, symbol)| (symbol.qualified_name.as_str(), ordinal));
    let traits = traits.collect::<BTreeMap<_, _>>();
    let declared = symbols.iter().filter_map(|symbol| {
        let ordinal = traits.get(symbol.container.as_deref()?)?;
        Some((RustIteratorMethod::parse(&symbol.name)?, *ordinal))
    });
    declared.collect()
}

impl ReferenceOwner {
    fn of(file: &File<'_>, implementation: &StaticInherentImpl) -> Option<Self> {
        let ordinal = file.declarations().at(implementation.type_path)?;
        let owner = Target {
            file: file.document,
            symbol: &file.document.facts.symbols()[ordinal],
        };
        if !structural_owner(owner) || !owner.symbol.name.starts_with('&') {
            return None;
        }
        let referent = file.facts.references().iter().find(|reference| {
            reference.role == rift_core::ReferenceRole::Type
                && implementation.type_path.encloses(reference.target)
        })?;
        // Only `&`, a lifetime and `mut` may precede the referent's path.
        let prefix = file
            .text(ByteRange {
                start: implementation.type_path.start,
                end: referent.target.start,
            })?
            .strip_prefix('&')?
            .trim_start();
        let prefix = prefix
            .strip_prefix('\'')
            .map_or(prefix, |lifetime| {
                lifetime.trim_start_matches(|character: char| {
                    character.is_alphanumeric() || character == '_'
                })
            })
            .trim_start();
        let prefix = prefix
            .strip_prefix(RustKeyword::Mut.as_str())
            .unwrap_or(prefix);
        prefix.trim().is_empty().then_some(Self {
            ordinal,
            referent: referent.target,
        })
    }
}

impl File<'_> {
    /// The headers of the file, unless they would have to be read now.
    pub(in crate::static_resolution) fn ready_headers(&self) -> Option<&Arc<FileHeaders>> {
        let carried = self.carried.as_ref();
        carried
            .and_then(|carried| carried.source.headers.as_ref())
            .or_else(|| self.rust_headers.get()?.as_ref())
    }

    /// The headers of the file: those of the earlier publication when it did not change.
    pub(in crate::static_resolution) fn headers(&self) -> Option<&Arc<FileHeaders>> {
        self.ready_headers().or_else(|| {
            let read = || FileHeaders::of(self).map(Arc::new);
            self.rust_headers.get_or_init(read).as_ref()
        })
    }

    /// Whether the file has a declaration that states a type or belongs to one.
    pub(in crate::static_resolution) fn has_members(&self) -> bool {
        let mut symbols = self.document.facts.symbols().iter();
        !self.facts.declared_types().is_empty()
            || !self.facts.inherent_impls().is_empty()
            || symbols.any(|symbol| RustSymbolKind::Field.matches(symbol.kind))
    }

    /// Fails unless the headers taken over are those the tables of the file give.
    #[cfg(test)]
    pub(super) fn check_headers(&self, fresh: &File<'_>) {
        let ready = self.ready_headers().map(Arc::as_ref);
        let read = FileHeaders::of(fresh);
        let path = self.document.path.as_str();
        assert_eq!(ready, read.as_ref(), "the headers of {path}");
    }
}
