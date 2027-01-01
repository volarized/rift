//! Captured uses of one snapshot as edges between symbols, read from its occurrence records.

use std::collections::BTreeMap;

use rift_core::{DeclarationBinding, ProjectPath, SourceRange, SourceUnitId};
use rift_error::RiftError;
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress};
use rift_protocol::index::StoredEdge;
use rift_protocol::occurrence::StoredOccurrence;
use rift_protocol::read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, Extensions};

/// One captured use: the symbol that owns it, the symbol it reaches, and where it is written.
#[derive(Clone, Debug)]
pub struct CapturedEdge {
    from: SymbolAddress,
    to: SymbolAddress,
    kind: EdgeKind,
    occurrence: DeclarationBinding,
    callee: Option<rift_syntax::ByteRange>,
    target_source: Option<DeclarationBinding>,
    target_revision: Option<rift_protocol::revision::Revision>,
    target_owner: Option<rift_protocol::identity::SymbolAddressNamespace>,
    derivation: EdgeDerivation,
}

impl CapturedEdge {
    /// The symbol whose contribution owns the use.
    #[must_use]
    pub const fn from(&self) -> &SymbolAddress {
        &self.from
    }

    /// The symbol the use reaches.
    #[must_use]
    pub const fn to(&self) -> &SymbolAddress {
        &self.to
    }

    /// The publication owner selected by the target's source or revision.
    #[must_use]
    pub fn target_owner(&self) -> Option<rift_protocol::identity::SymbolAddressNamespace> {
        self.target_revision
            .as_ref()
            .and_then(rift_protocol::revision::Revision::owner)
            .or_else(|| {
                self.target_source.as_ref().map(|binding| {
                    binding
                        .unit()
                        .source_owner()
                        .cloned()
                        .unwrap_or(rift_protocol::identity::SymbolNamespace::Local)
                })
            })
            .or_else(|| self.target_owner.clone())
    }

    /// The portable relation of the use.
    #[must_use]
    pub const fn kind(&self) -> EdgeKind {
        self.kind
    }

    /// Where the use is written: source unit and byte range.
    #[must_use]
    pub const fn occurrence(&self) -> &DeclarationBinding {
        &self.occurrence
    }

    /// The authored callee range of a call, which independently resolved call sites name.
    #[must_use]
    pub const fn static_callee(&self) -> Option<rift_syntax::ByteRange> {
        self.callee
    }

    /// The use as a static edge claim at its occurrence.
    #[must_use]
    pub fn to_protocol(&self) -> StoredEdge {
        StoredEdge {
            producer: None,
            from: self.from.clone(),
            to: self.to.clone(),
            kind: ExactKind(self.kind.as_ref().to_owned()),
            kinds: vec![self.kind],
            occurrence: Some((&self.occurrence).into()),
            target_source: self.target_source.as_ref().map(Into::into),
            target_revision: self.target_revision.clone(),
            provider: EdgeProvider::Static,
            derivation: self.derivation,
            confidence: None,
            extensions: Extensions::default(),
        }
    }
}

/// The captured static uses of one snapshot, by owning and by reached symbol.
#[derive(Debug, Default)]
pub struct CapturedEdges {
    edges: Vec<CapturedEdge>,
    outgoing: BTreeMap<SymbolAddress, Vec<usize>>,
    incoming: BTreeMap<SymbolAddress, Vec<usize>>,
    modules: BTreeMap<SourceUnitId, SymbolAddress>,
}

impl CapturedEdges {
    /// Reads the owned static records in project files. Candidates of one symbol and repeated
    /// expansions of one expression are one edge.
    pub(crate) fn new(
        index: &rift_index::WorkspaceIndex,
        records: &[StoredOccurrence],
    ) -> Result<Self, RiftError> {
        let mut found = BTreeMap::new();
        let mut modules = BTreeMap::new();
        for record in records {
            let (Some(owner), EdgeProvider::Static) = (&record.owner, record.provider) else {
                continue;
            };
            let Some(occurrence) = binding(index, &record.source, SourceRange::new)? else {
                continue;
            };
            let from = &owner.candidate.owner;
            if from.path().declarations().is_empty() {
                modules
                    .entry(occurrence.unit().clone())
                    .or_insert_with(|| from.clone());
            }
            let key = record.key.split('#').next().unwrap_or_default();
            let callee = key_range(key)
                .map(|range| decoded(index, occurrence.unit(), range.start, range.end))
                .transpose()?;
            let target_source = match &record.target.source {
                Some(source) => binding(index, source, SourceRange::restore)?,
                None => None,
            };
            for &kind in &record.kinds {
                let to = &record.target.candidate.owner;
                // Edges of one owner keep their source order.
                let identity = (
                    from.clone(),
                    occurrence.unit().clone(),
                    occurrence.range().start(),
                    occurrence.range().end(),
                    key.to_owned(),
                    kind,
                    to.clone(),
                    record.target.revision.clone(),
                );
                found.entry(identity).or_insert_with(|| CapturedEdge {
                    from: from.clone(),
                    to: to.clone(),
                    kind,
                    occurrence: occurrence.clone(),
                    callee: (kind == EdgeKind::Calls).then_some(callee).flatten(),
                    target_source: target_source.clone(),
                    target_revision: record.target.revision.clone(),
                    target_owner: None,
                    derivation: record.derivation,
                });
            }
        }
        let mut edges = Self {
            modules,
            ..Self::default()
        };
        for (position, edge) in found.into_values().enumerate() {
            edges
                .outgoing
                .entry(edge.from.clone())
                .or_default()
                .push(position);
            edges
                .incoming
                .entry(edge.to.clone())
                .or_default()
                .push(position);
            edges.edges.push(edge);
        }
        Ok(edges)
    }

    pub(crate) fn retain_target_owners(
        &mut self,
        owners: &BTreeMap<SymbolAddress, rift_protocol::identity::SymbolAddressNamespace>,
    ) {
        for edge in &mut self.edges {
            edge.target_owner = owners.get(&edge.to).cloned();
        }
    }

    /// Uses the contributions of `from` own.
    #[must_use]
    pub fn outgoing(&self, from: &SymbolAddress) -> Vec<&CapturedEdge> {
        self.at(self.outgoing.get(from))
    }

    /// Uses that reach `to`.
    #[must_use]
    pub fn incoming(&self, to: &SymbolAddress) -> Vec<&CapturedEdge> {
        self.at(self.incoming.get(to))
    }

    /// Every captured edge, as [`Self::edges`] orders them.
    pub(crate) fn into_edges(self) -> Vec<CapturedEdge> {
        self.edges
    }

    /// Every captured edge.
    pub fn edges(&self) -> impl Iterator<Item = &CapturedEdge> {
        self.edges.iter()
    }

    /// The module that owns the module-scope uses of `unit`.
    #[must_use]
    pub fn edge_module(&self, unit: &SourceUnitId) -> Option<&SymbolAddress> {
        self.modules.get(unit)
    }

    fn at(&self, positions: Option<&Vec<usize>>) -> Vec<&CapturedEdge> {
        positions
            .into_iter()
            .flatten()
            .map(|position| &self.edges[*position])
            .collect()
    }
}

/// The project unit and byte range of `source`, which `range_of` checks; `None` outside
/// project files or without a range. A use is never empty; the module of an empty file is.
fn binding(
    index: &rift_index::WorkspaceIndex,
    source: &SourceAddress,
    range_of: fn(u64, u64) -> Result<SourceRange, RiftError>,
) -> Result<Option<DeclarationBinding>, RiftError> {
    let (SourceNamespace::Local, SourceTarget::Path(path), Some(range)) =
        (source.namespace(), source.target(), source.range())
    else {
        return Ok(None);
    };
    let unit = SourceUnitId::for_project(&ProjectPath::new(path)?)?;
    let at = decoded(index, &unit, range.start, range.end)?;
    Ok(Some(DeclarationBinding::new(
        unit,
        range_of(at.start, at.end)?,
    )))
}

/// Stored occurrences are public addresses. Matching against syntax and
/// engine locations uses decoded offsets until the final graph projection.
fn decoded(
    index: &rift_index::WorkspaceIndex,
    unit: &SourceUnitId,
    start: u64,
    end: u64,
) -> Result<rift_syntax::ByteRange, RiftError> {
    let path = ProjectPath::new(unit.key().as_str())?;
    let Some(file) = index.file(&path) else {
        return Ok(rift_syntax::ByteRange { start, end });
    };
    let range = file
        .decoded_range(&rift_protocol::read::TextRange { start, end })
        .ok_or_else(|| {
            rift_error::errors::server::search_coverage_unavailable()
                .operation("captured edges")
                .error()
        })?;
    Ok(rift_syntax::ByteRange {
        start: range.start,
        end: range.end,
    })
}

/// The byte range an occurrence key spells as `start-end`.
fn key_range(key: &str) -> Option<rift_syntax::ByteRange> {
    let (start, end) = key.split_once('-')?;
    Some(rift_syntax::ByteRange {
        start: start.parse().ok()?,
        end: end.parse().ok()?,
    })
}
