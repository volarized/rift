//! The primary syntax declarations admitted in one exact captured publication.

use std::sync::Arc;

use rift_core::{ContributionReference, DeclarationBinding};
use rift_provider::{NormalizedGraph, PublicationSet, SourceBindings};
use rift_syntax::{SyntaxFacts, SyntaxSymbol};

use super::Target;

/// A default project publication skips package-only symbols, then appends aliases.
/// Each word records the first emitted ordinal and the symbols the builder emitted.
#[derive(Clone, Debug, Default)]
pub(crate) struct ProjectSymbolOrdinals(Option<Arc<[(usize, u64)]>>);

impl ProjectSymbolOrdinals {
    pub(crate) fn project(facts: &SyntaxFacts, primary_count: usize) -> Option<Self> {
        let symbols = facts.symbols();
        if symbols.len() == primary_count {
            return Some(Self::default());
        }
        let mut first = 0usize;
        let words = symbols
            .chunks(64)
            .map(|chunk| {
                let before = first;
                let mut mask = 0;
                for (bit, symbol) in chunk.iter().enumerate() {
                    if !symbol.is_package_binding() || symbol.is_rust_library_root() {
                        mask |= 1_u64 << bit;
                        first += 1;
                    }
                }
                (before, mask)
            })
            .collect::<Vec<_>>();
        (first == primary_count).then(|| Self(Some(words.into())))
    }

    fn ordinal(&self, facts: &SyntaxFacts, symbol: &SyntaxSymbol) -> Option<usize> {
        let index = facts.symbols().element_offset(symbol)?;
        let Some(words) = &self.0 else {
            return Some(index);
        };
        let (before, mask) = *words.get(index / 64)?;
        let bit = 1_u64 << (index % 64);
        (mask & bit != 0).then(|| before + (mask & (bit - 1)).count_ones() as usize)
    }

    pub(crate) fn retained_heap<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        match &self.0 {
            Some(words) => {
                rift_protocol::retained_arc_material(words, tracker, |_, tracker| (0, tracker))
            }
            None => (0, tracker),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CapturedRows<'a> {
    publication: &'a PublicationSet,
    primary: &'a ProjectSymbolOrdinals,
    facts: &'a SyntaxFacts,
    placement: &'a rift_syntax::DocumentPlacement,
    revision: rift_core::ProviderRevision,
    bindings: SourceBindings<'a>,
}

impl<'source> CapturedRows<'source> {
    pub(crate) fn bind(
        publication: &'source PublicationSet,
        facts: &'source SyntaxFacts,
        placement: &'source rift_syntax::DocumentPlacement,
        primary: &'source ProjectSymbolOrdinals,
        rows: std::ops::Range<usize>,
    ) -> Option<Self> {
        let mut providers = publication.publications();
        let provider = providers.next()?;
        if providers.next().is_some()
            || provider.provider().as_str() != rift_syntax::SYNTAX_PROVIDER_ID
        {
            return None;
        }
        Some(Self {
            publication,
            facts,
            placement,
            revision: provider.revision(),
            primary,
            bindings: provider.source_bindings(rows, placement.unit())?,
        })
    }

    pub(super) fn range(self, graph: &NormalizedGraph) -> Option<std::ops::Range<usize>> {
        std::ptr::eq(self.publication, graph.publications().as_ref()).then(|| self.bindings.range())
    }

    pub(super) fn lookup(
        self,
        graph: &NormalizedGraph,
        provider: &rift_core::ProviderId,
        publication: rift_core::ProviderRevision,
        target: Target<'_>,
    ) -> Option<(
        &'source ContributionReference,
        usize,
        &'source DeclarationBinding,
    )> {
        if !std::ptr::eq(self.publication, graph.publications().as_ref())
            || self.revision != publication
            || provider.as_str() != rift_syntax::SYNTAX_PROVIDER_ID
            || !std::ptr::eq(self.facts, target.file.facts)
            || !std::ptr::eq(self.placement, target.file.placement)
        {
            return None;
        }
        let local = self.primary.ordinal(target.file.facts, target.symbol)?;
        let (ordinal, reference, binding) = self.bindings.at(local)?;
        let position = graph.syntax_record_position(ordinal)?;
        Some((reference, position, binding))
    }
}
