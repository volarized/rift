//! Lookup tables that keep syntax ordinals across captured publications.

use rift_syntax::ShippedLanguage;
use std::ops::Range;
use std::sync::OnceLock;

use rift_syntax::{ByteRange, StaticFacts, SyntaxSymbol};

use super::StaticSource;
use crate::EnclosingDefinitions;

#[derive(Debug)]
pub(super) struct Declarations {
    pub(super) names: Box<[usize]>,
    pub(super) ranges: Box<[(ByteRange, Option<usize>)]>,
    pub(super) callables: EnclosingDefinitions<usize>,
    pub(super) package_bindings: Box<[usize]>,
    pub(super) used: usize,
    pub(super) bytes: OnceLock<usize>,
}

impl Declarations {
    pub(super) fn reusable(document: &StaticSource<'_>, facts: &StaticFacts) -> bool {
        // Smaller files take less work to assemble than maintaining a retained table.
        const SYMBOLS_MIN: usize = 24;
        document.replay_facts.is_some()
            && document
                .language()
                .is_some_and(ShippedLanguage::is_ecmascript)
            && document.facts.symbols().len() >= SYMBOLS_MIN
            && facts.conditional_items().is_empty()
    }

    pub(super) fn names(&self, name: &str, symbols: &[SyntaxSymbol]) -> &[usize] {
        let start = self
            .names
            .partition_point(|&ordinal| symbols[ordinal].qualified_name.as_str() < name);
        let matching = &self.names[start..];
        let end = matching.partition_point(|&ordinal| symbols[ordinal].qualified_name == name);
        &matching[..end]
    }

    pub(super) fn contains(&self, range: ByteRange) -> bool {
        self.position(range).is_ok()
    }

    pub(super) fn at(&self, range: ByteRange) -> Option<usize> {
        self.ranges.get(self.position(range).ok()?)?.1
    }

    pub(super) fn in_range(&self, bounds: Range<ByteRange>) -> &[(ByteRange, Option<usize>)] {
        let lower = self.position(bounds.start).unwrap_or_else(|index| index);
        let upper = self.position(bounds.end).unwrap_or_else(|index| index);
        &self.ranges[lower..upper]
    }

    fn position(&self, range: ByteRange) -> Result<usize, usize> {
        self.ranges
            .binary_search_by_key(&range, |&(range, _)| range)
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (callables, tracker) = self.callables.get_heap_size_with_tracker(tracker);
        let bytes = callables
            .saturating_add(std::mem::size_of_val(self.names.as_ref()))
            .saturating_add(std::mem::size_of_val(self.ranges.as_ref()))
            .saturating_add(std::mem::size_of_val(self.package_bindings.as_ref()));
        (bytes, tracker)
    }

    pub(super) fn bytes(&self) -> usize {
        *self.bytes.get_or_init(|| {
            let (bytes, _) = self.retained_size(get_size2::StandardTracker::new());
            // Count the table allocation and its slot in the retained map.
            bytes
                .saturating_add(std::mem::size_of::<Self>())
                .saturating_add(2 * std::mem::size_of::<usize>())
                .saturating_add(128)
        })
    }
}
