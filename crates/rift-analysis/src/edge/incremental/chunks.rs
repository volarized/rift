//! Accepted intervals for complete immutable primary occurrence chunks.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Weak};

use get_size2::{GetSize as _, GetSizeTracker};
use rift_core::SourceUnitId;
use rift_protocol::identity::SymbolAddress;
use rift_provider::NormalizedTarget;

use super::{
    Cursor, DefinitionCursor, DefinitionSpans, FileModuleReference, StaticOccurrence, View,
};
use crate::EnclosingDefinitions;

type Rows = Arc<Vec<StaticOccurrence>>;
type Definitions = EnclosingDefinitions<SymbolAddress>;

#[derive(Debug, Clone)]
struct Receipt {
    // Keeping the allocation's Weak excludes address reuse after the rows are released.
    rows: Weak<Vec<StaticOccurrence>>,
    definitions: Option<Weak<Definitions>>,
    module: Option<SymbolAddress>,
    mode: FileModuleReference,
    lane: u8,
    candidates: Range<usize>,
    eligible: usize,
}

#[derive(Debug, Default)]
pub(super) struct Receipts {
    by_rows: BTreeMap<usize, Receipt>,
    pub(super) carried: usize,
}

pub(super) fn eligible(row: &StaticOccurrence) -> bool {
    matches!(row.target, NormalizedTarget::Symbol(_))
        && (row.edge_kind.is_none() || row.edge_from.is_some())
}

impl Receipts {
    fn get(&self, owner: &Rows) -> Option<&Receipt> {
        self.by_rows.get(&Arc::as_ptr(owner).addr())
    }

    pub(super) fn eligible(&self, owner: &Rows) -> Option<usize> {
        Some(self.get(owner)?.eligible)
    }

    // A missing receipt always takes the row-by-row path.
    fn accepts(&self) -> bool {
        self.by_rows.len() < 32_768
    }

    pub(super) fn retained<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        rift_protocol::retained_map_material(&self.by_rows, tracker, |row, mut tracker| {
            let mut bytes = 0usize;
            if row.rows.strong_count() == 0 && tracker.track(row.rows.as_ptr().cast::<()>()) {
                bytes += size_of::<Vec<StaticOccurrence>>() + 2 * size_of::<usize>();
            }
            if let Some(spans) = &row.definitions
                && spans.strong_count() == 0
                && tracker.track(spans.as_ptr().cast::<()>())
            {
                bytes += size_of::<Definitions>() + 2 * size_of::<usize>();
            }
            let (module, tracker) = row.module.get_heap_size_with_tracker(tracker);
            (bytes.saturating_add(module), tracker)
        })
    }
}

pub(super) struct ChunkObserver<'pass, 'rows> {
    pub(super) definitions: &'pass mut DefinitionCursor<'rows>,
    pub(super) spans: &'rows DefinitionSpans,
    pub(super) modules: &'rows BTreeMap<SourceUnitId, SymbolAddress>,
    pub(super) mode: FileModuleReference,
    pub(super) lane: u8,
    pub(super) previous: Option<&'pass Receipts>,
    pub(super) next: &'pass mut Receipts,
}

impl<'rows> ChunkObserver<'_, 'rows> {
    pub(super) fn carry(&mut self, owner: &Rows, cursor: &mut Cursor<'_>) -> bool {
        let Some(prior) = self.previous.and_then(|held| held.get(owner)) else {
            return false;
        };
        let unit = owner[0].binding.unit();
        if cursor.changed.is_some()
            || cursor.read != prior.candidates.start
            || prior.candidates.end > cursor.prior.map_or(0, |unit| unit.inputs.len())
            || prior.lane != self.lane
            || prior.mode != self.mode
            || prior.module.as_ref() != self.modules.get(unit)
            || prior.definitions.as_ref().map(Weak::as_ptr)
                != self.spans.0.get(unit).map(Arc::as_ptr)
        {
            return false;
        }
        cursor.read = prior.candidates.end;
        self.next.carried += owner.len();
        if self.next.accepts() {
            self.next
                .by_rows
                .insert(Arc::as_ptr(owner).addr(), prior.clone());
        }
        true
    }

    pub(super) fn observe(
        &mut self,
        owner: Option<&Rows>,
        group: &'rows [StaticOccurrence],
        cursor: &mut Cursor<'_>,
    ) {
        let begin = cursor.read;
        let mut possible = 0;
        for row in group {
            if eligible(row) {
                possible += 1;
                if let Some(view) =
                    View::occurrence(row, self.definitions, self.spans, self.modules, self.mode)
                {
                    cursor.observe(self.lane, view);
                }
            }
        }
        // Only record a complete homogeneous chunk already witnessed by replay; adding
        // the receipt must not anchor unadmitted rows during usage projection.
        if let Some(owner) = owner
            && Arc::weak_count(owner) > 0
            && self.next.accepts()
        {
            let unit = group[0].binding.unit();
            self.next.by_rows.insert(
                Arc::as_ptr(owner).addr(),
                Receipt {
                    rows: Arc::downgrade(owner),
                    definitions: self.spans.0.get(unit).map(Arc::downgrade),
                    module: self.modules.get(unit).cloned(),
                    lane: self.lane,
                    mode: self.mode,
                    candidates: begin..cursor.read,
                    eligible: possible,
                },
            );
        }
    }
}
