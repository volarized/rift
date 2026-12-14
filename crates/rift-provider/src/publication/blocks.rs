//! Source-local admission material and the exact revisions that publish it.

use std::ops::Range;
use std::sync::{Arc, OnceLock};

use get_size2::{GetSize, GetSizeTracker};
use rift_core::{
    Contribution, ProviderId, ProviderRevision, SourceApplicability, SourceRevision, SourceUnitId,
    TreeRevision,
};
use rift_error::{RiftError, errors};
use rift_protocol::identity::SymbolAddress;

type Scope = (ProviderRevision, SourceRevision, TreeRevision);

#[derive(Debug)]
struct Source {
    provider: ProviderId,
    unit: SourceUnitId,
    origin: Scope,
    rows: Box<[Contribution]>,
    relations: Box<[usize]>,
    key_bytes: usize,
    anchors: Option<(SymbolAddress, SymbolAddress)>,
    equivalence_free: bool,
}

pub(crate) struct SourcePart<'a> {
    pub(crate) start: usize,
    pub(crate) unit: &'a SourceUnitId,
    pub(crate) rows: &'a [Contribution],
    pub(crate) anchors: Option<&'a (SymbolAddress, SymbolAddress)>,
}

pub(crate) struct SharedSource<'a> {
    pub(crate) len: usize,
    pub(crate) unit: &'a SourceUnitId,
    pub(crate) anchors: Option<(&'a SymbolAddress, &'a SymbolAddress)>,
}

/// Provider-local references and physical bindings of one admitted source block.
#[derive(Clone, Copy, Debug)]
pub struct SourceBindings<'a> {
    rows: &'a [Contribution],
    start: usize,
}

impl<'a> SourceBindings<'a> {
    pub(crate) fn same_material(self, other: SourceBindings<'_>) -> bool {
        std::ptr::eq(self.rows, other.rows)
    }

    /// The current absolute provider positions of this complete source block.
    #[must_use]
    pub fn range(self) -> Range<usize> {
        self.start..self.start + self.rows.len()
    }

    /// Absolute provider ordinal, revision-independent reference and physical binding.
    #[must_use]
    pub fn at(
        self,
        local: usize,
    ) -> Option<(
        usize,
        &'a rift_core::ContributionReference,
        &'a rift_core::DeclarationBinding,
    )> {
        let row = self.rows.get(local)?;
        Some((self.start + local, row.key().reference(), row.source()?))
    }
}

/// One source's checked provider rows, carried only after its source and placement agree.
#[derive(Clone, Debug)]
pub struct SourceBlock {
    source: Arc<Source>,
    scope: Scope,
}

impl SourceBlock {
    /// Checks a source's physical bindings, exact applicability, and provider keys.
    ///
    /// # Errors
    /// Returns a provider error when any row has a different provider, binding or revision.
    pub fn new(
        provider: &ProviderId,
        unit: &SourceUnitId,
        scope: Scope,
        rows: Vec<Contribution>,
    ) -> Result<Self, RiftError> {
        let mut relations = Vec::new();
        let mut minimum: Option<&SymbolAddress> = None;
        let mut maximum: Option<&SymbolAddress> = None;
        let mut equivalence_free = true;
        let mut key_bytes = 0usize;
        for (ordinal, row) in rows.iter().enumerate() {
            if row.key().reference().provider() != provider {
                return errors::provider::publication_provider_mismatch()
                    .field("contribution.provider")
                    .fail();
            }
            if row.key().publication() != scope.0 || row.applicability() != exact(scope) {
                return errors::provider::publication_revision_mismatch()
                    .field("contribution.publication")
                    .fail();
            }
            if row.source().is_none_or(|binding| binding.unit() != unit) {
                return errors::provider::publication_source_mismatch()
                    .field("contribution.source")
                    .fail();
            }
            key_bytes = key_bytes
                .saturating_add(super::positions::key_bytes(row.key().reference().symbol()));
            if !row.edges().is_empty() || !row.references().is_empty() {
                relations.push(ordinal);
            }
            if let Some(anchor) = row.identity_anchor() {
                minimum = Some(minimum.map_or(anchor, |old| old.min(anchor)));
                maximum = Some(maximum.map_or(anchor, |old| old.max(anchor)));
            }
            equivalence_free &= row.equivalence().is_empty();
        }
        let anchors = minimum.zip(maximum).map(|(a, b)| (a.clone(), b.clone()));
        Ok(Self {
            scope,
            source: Arc::new(Source {
                provider: provider.clone(),
                unit: unit.clone(),
                origin: scope,
                rows: rows.into_boxed_slice(),
                relations: relations.into_boxed_slice(),
                key_bytes,
                anchors,
                equivalence_free,
            }),
        })
    }

    /// Number of admitted provider rows in this source.
    #[must_use]
    pub fn len(&self) -> usize {
        self.source.rows.len()
    }

    /// Whether the source admits no provider rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.source.rows.is_empty()
    }
}

fn exact(scope: Scope) -> SourceApplicability {
    SourceApplicability::Exact {
        source_revision: scope.1,
        tree_revision: scope.2,
    }
}

#[derive(Debug)]
struct Part {
    end: usize,
    block: SourceBlock,
    current: OnceLock<Box<[Contribution]>>,
}

impl Part {
    fn available(&self) -> Option<&[Contribution]> {
        if self.block.scope == self.block.source.origin {
            Some(&self.block.source.rows)
        } else {
            self.current.get().map(AsRef::as_ref)
        }
    }

    fn rebound(&self) -> impl Iterator<Item = Contribution> {
        let source = &self.block.source;
        source.rows.iter().map(|row| {
            row.at_exact_revision((source.origin.1, source.origin.2), self.block.scope)
                .expect("source block rows have their checked origin scope")
        })
    }

    fn rows(&self) -> &[Contribution] {
        self.available()
            .unwrap_or_else(|| self.current.get_or_init(|| self.rebound().collect()))
    }
}

#[derive(Debug)]
pub(super) struct Blocks {
    parts: Vec<Part>,
    dense: OnceLock<Box<[Contribution]>>,
    scope: Scope,
}

impl Blocks {
    pub(super) fn new(
        provider: &ProviderId,
        scope: Scope,
        blocks: Vec<SourceBlock>,
        limit: usize,
    ) -> Result<Self, RiftError> {
        let mut parts = Vec::new();
        let mut end = 0usize;
        for block in blocks {
            if &block.source.provider != provider {
                return errors::provider::publication_provider_mismatch()
                    .field("contribution.provider")
                    .fail();
            }
            if scope != block.scope {
                return errors::provider::publication_revision_mismatch()
                    .field("contribution.publication")
                    .fail();
            }
            if block.is_empty() {
                continue;
            }
            end = end.checked_add(block.len()).ok_or_else(|| {
                errors::provider::publication_provider_contribution_limit()
                    .field("contributions")
                    .error()
            })?;
            if end > limit {
                return errors::provider::publication_provider_contribution_limit()
                    .field("contributions")
                    .fail();
            }
            parts.push(Part {
                end,
                block,
                current: OnceLock::new(),
            });
        }
        Ok(Self {
            parts,
            dense: OnceLock::new(),
            scope,
        })
    }

    fn part(&self, index: usize) -> Option<(&Part, usize)> {
        let i = self.parts.partition_point(|part| part.end <= index);
        let part = self.parts.get(i)?;
        Some((part, index - (part.end - part.block.len())))
    }

    pub(super) fn relation_templates(&self) -> impl Iterator<Item = &Contribution> {
        self.parts.iter().flat_map(|part| {
            let source = &part.block.source;
            source.relations.iter().map(|&i| &source.rows[i])
        })
    }
}

#[derive(Debug)]
pub(super) enum Rows {
    Dense(Box<[Contribution]>),
    Captured(Blocks),
}

impl Rows {
    pub(super) fn source_bindings(
        &self,
        range: Range<usize>,
        unit: &SourceUnitId,
    ) -> Option<SourceBindings<'_>> {
        let Self::Captured(blocks) = self else {
            return None;
        };
        let (part, offset) = blocks.part(range.start)?;
        (offset == 0 && part.end == range.end && &part.block.source.unit == unit).then_some(
            SourceBindings {
                rows: &part.block.source.rows,
                start: range.start,
            },
        )
    }

    pub(super) fn source_parts(&self) -> Option<impl Iterator<Item = SourcePart<'_>>> {
        let Self::Captured(blocks) = self else {
            return None;
        };
        Some(blocks.parts.iter().map(|part| {
            let source = &part.block.source;
            SourcePart {
                start: part.end - source.rows.len(),
                unit: &source.unit,
                rows: &source.rows,
                anchors: source.anchors.as_ref(),
            }
        }))
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Dense(rows) => rows.len(),
            Self::Captured(rows) => rows.parts.last().map_or(0, |p| p.end),
        }
    }

    pub(super) fn iter_current(&self) -> impl Iterator<Item = &Contribution> {
        let (dense, blocks) = match self {
            Self::Dense(rows) => (Some(rows.as_ref()), None),
            Self::Captured(blocks) => match blocks.dense.get() {
                Some(dense) => (Some(dense.as_ref()), None),
                None => (None, Some(blocks)),
            },
        };
        dense.into_iter().flatten().chain(
            blocks
                .into_iter()
                .flat_map(|b| b.parts.iter().flat_map(Part::rows)),
        )
    }
    pub(super) fn current(&self) -> &[Contribution] {
        match self {
            Self::Dense(rows) => rows,
            Self::Captured(rows) => rows.dense.get_or_init(|| {
                let mut out = Vec::with_capacity(self.len());
                for part in &rows.parts {
                    if let Some(available) = part.available() {
                        out.extend_from_slice(available);
                    } else {
                        out.extend(part.rebound());
                    }
                }
                out.into_boxed_slice()
            }),
        }
    }

    pub(super) fn at(&self, i: usize) -> Option<&Contribution> {
        match self {
            Self::Dense(rows) => rows.get(i),
            Self::Captured(rows) => {
                if let Some(dense) = rows.dense.get() {
                    return dense.get(i);
                }
                let (part, offset) = rows.part(i)?;
                part.rows().get(offset)
            }
        }
    }

    pub(super) fn templates(&self, range: Range<usize>) -> impl Iterator<Item = &Contribution> {
        let mut next = range.start;
        std::iter::from_fn(move || {
            if next >= range.end {
                return None;
            }
            let chunk = self.chunk(next)?;
            let len = chunk.len().min(range.end - next);
            next += len;
            Some(&chunk[..len])
        })
        .flatten()
    }

    pub(super) fn chunk(&self, i: usize) -> Option<&[Contribution]> {
        match self {
            Self::Dense(rows) => rows.get(i..).filter(|rows| !rows.is_empty()),
            Self::Captured(rows) => {
                let (part, offset) = rows.part(i)?;
                part.block.source.rows.get(offset..)
            }
        }
    }

    pub(super) fn extract(
        &self,
        range: Range<usize>,
        provider: &ProviderId,
        unit: &SourceUnitId,
        previous: Scope,
        next: Scope,
    ) -> Option<SourceBlock> {
        if range.start > range.end || range.end > self.len() {
            return None;
        }
        if let Self::Captured(rows) = self
            && !range.is_empty()
        {
            if rows.scope != previous {
                return None;
            }
            let (part, offset) = rows.part(range.start)?;
            if &part.block.source.unit != unit {
                return None;
            }
            if offset == 0 && range.end == part.end {
                return Some(SourceBlock {
                    source: Arc::clone(&part.block.source),
                    scope: next,
                });
            }
        }
        let owned = range
            .map(|i| self.at(i).cloned())
            .collect::<Option<Vec<_>>>()?;
        let mut block = SourceBlock::new(provider, unit, previous, owned).ok()?;
        block.scope = next;
        Some(block)
    }

    /// Immutable source material shared at equal offsets, including its physical unit and anchor bounds.
    pub(super) fn shared<'a>(
        &'a self,
        i: usize,
        other: &Self,
        j: usize,
    ) -> Option<SharedSource<'a>> {
        let (Self::Captured(a), Self::Captured(b)) = (self, other) else {
            return None;
        };
        let (a, left) = a.part(i)?;
        let (b, right) = b.part(j)?;
        let source = &a.block.source;
        (left == right && Arc::ptr_eq(source, &b.block.source)).then(|| SharedSource {
            len: source.rows.len() - left,
            unit: &source.unit,
            anchors: source.anchors.as_ref().map(|(a, b)| (a, b)),
        })
    }

    pub(super) fn carried_key_bytes(
        &self,
        start: usize,
        prior: &Self,
        old: usize,
        len: usize,
        provider: &ProviderId,
        revision: ProviderRevision,
    ) -> Option<usize> {
        let mut bytes = 0usize;
        let mut offset = 0;
        while offset < len {
            let next = self.chunk(start + offset)?;
            let before = prior.chunk(old + offset)?;
            let count = next.len().min(before.len()).min(len - offset);
            if let (Self::Captured(a), Self::Captured(b)) = (self, prior)
                && let (Some((a, left)), Some((b, right))) =
                    (a.part(start + offset), b.part(old + offset))
                && left == 0
                && right == 0
                && count == a.block.len()
                && Arc::ptr_eq(&a.block.source, &b.block.source)
            {
                bytes = bytes.saturating_add(a.block.source.key_bytes);
            } else {
                for (next, before) in next[..count].iter().zip(&before[..count]) {
                    let key = next.key();
                    let old = before.key().reference().symbol();
                    if (matches!(self, Self::Dense(_)) && key.publication() != revision)
                        || key.reference().provider() != provider
                        || !std::ptr::eq(old.as_str(), key.reference().symbol().as_str())
                    {
                        return None;
                    }
                    bytes = bytes.saturating_add(super::positions::key_bytes(old));
                }
            }
            offset += count;
        }
        Some(bytes)
    }

    pub(super) fn exact(&self, scope: (SourceRevision, TreeRevision)) -> bool {
        match self {
            Self::Dense(rows) => rows.iter().all(|row| {
                row.applicability()
                    == (SourceApplicability::Exact {
                        source_revision: scope.0,
                        tree_revision: scope.1,
                    })
                    && row.equivalence().is_empty()
            }),
            Self::Captured(rows) => {
                (rows.scope.1, rows.scope.2) == scope
                    && rows.parts.iter().all(|p| p.block.source.equivalence_free)
            }
        }
    }

    pub(super) fn rebound_rows(&self) -> usize {
        let Self::Captured(blocks) = self else {
            return 0;
        };
        blocks
            .parts
            .iter()
            .filter(|part| {
                part.block.scope != part.block.source.origin
                    && (blocks.dense.get().is_some() || part.current.get().is_some())
            })
            .map(|part| part.block.len())
            .sum()
    }

    pub(super) fn retained<T: GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let measure = |rows: &[Contribution], tracker| {
            rift_protocol::retained_sequence_material(
                rows,
                std::mem::size_of_val(rows),
                tracker,
                GetSize::get_heap_size_with_tracker,
            )
        };
        match self {
            Self::Dense(rows) => measure(rows, tracker),
            Self::Captured(blocks) => {
                let mut size = blocks
                    .parts
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Part>());
                let mut tr = tracker;
                for part in &blocks.parts {
                    let (one, t) = rift_protocol::retained_arc_material(
                        &part.block.source,
                        tr,
                        |source, tr| {
                            let (bytes, tr) = measure(&source.rows, tr);
                            let (unit, tr) = source.unit.get_heap_size_with_tracker(tr);
                            let (provider, tr) = source.provider.get_heap_size_with_tracker(tr);
                            let (anchors, tr) = source.anchors.get_heap_size_with_tracker(tr);
                            (
                                bytes
                                    .saturating_add(unit)
                                    .saturating_add(provider)
                                    .saturating_add(anchors)
                                    .saturating_add(std::mem::size_of_val(
                                        source.relations.as_ref(),
                                    )),
                                tr,
                            )
                        },
                    );
                    size = size.saturating_add(one);
                    tr = t;
                    if let Some(rows) = part.current.get() {
                        let (one, t) = measure(rows, tr);
                        size = size.saturating_add(one);
                        tr = t;
                    }
                }
                if let Some(rows) = blocks.dense.get() {
                    let (one, t) = measure(rows, tr);
                    size = size.saturating_add(one);
                    tr = t;
                }
                (size, tr)
            }
        }
    }
}

#[cfg(test)]
mod tests;
