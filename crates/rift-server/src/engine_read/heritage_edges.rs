//! Inheritance edges from advertised LSP operations.

use rift_protocol::index::StoredEdge;

use lsp_types::Range;
use rift_core::ProjectPath;
use rift_error::RiftError;
use rift_lsp::{LineIndex, PositionEncoding};
use rift_protocol::read::{
    EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, Extensions, SymbolAddress,
    TraversalDirection,
};

use crate::ReadService;

pub(super) fn implementation_kind(symbol: &rift_syntax::SyntaxSymbol) -> Option<EdgeKind> {
    match symbol.kind {
        "trait_item" | "interface_declaration" | "interface" | "trait" => {
            Some(EdgeKind::Implements)
        }
        "class_declaration"
        | "class_definition"
        | "abstract_class_declaration"
        | "class"
        | "abstract_class" => Some(EdgeKind::Extends),
        _ => None,
    }
}

pub(super) fn edge_protocol(
    from: SymbolAddress,
    to: SymbolAddress,
    kind: EdgeKind,
    provider: EdgeProvider,
) -> StoredEdge {
    StoredEdge {
        target_source: None,
        target_revision: None,
        producer: None,
        from,
        to,
        kind: ExactKind(kind.as_ref().to_owned()),
        kinds: vec![kind],
        occurrence: None,
        provider,
        derivation: EdgeDerivation::Resolution,
        confidence: None,
        extensions: Extensions::default(),
    }
}

/// Keeps implementation replies only where the captured header establishes a direct edge.
pub(super) fn edge_implementation(
    reads: &ReadService,
    target: &SymbolAddress,
    path: &ProjectPath,
    (range, encoding): (Range, PositionEncoding),
    neighbor: Option<SymbolAddress>,
    provider: EdgeProvider,
    edges: &mut Vec<StoredEdge>,
) -> Result<(), RiftError> {
    let before = edges.len();
    edge_impl_header(
        reads,
        target,
        path,
        (range, encoding),
        EdgeKind::Implements,
        provider,
        edges,
    )?;
    if edges.len() != before {
        return Ok(());
    }
    let Some(from) = neighbor else { return Ok(()) };
    let identity = SymbolAddress::parse(from.as_str())?;
    let direct = reads
        .edges_at(&identity, TraversalDirection::Out)?
        .list()
        .into_iter()
        .any(|edge| edge.kind() == EdgeKind::Implements && edge.to() == target);
    if direct {
        edges.push(edge_protocol(
            from,
            SymbolAddress::parse(target.as_str())?,
            EdgeKind::Implements,
            provider,
        ));
    }
    Ok(())
}

pub(super) fn edge_impl_header(
    reads: &ReadService,
    target: &SymbolAddress,
    path: &ProjectPath,
    (range, encoding): (Range, PositionEncoding),
    kind: EdgeKind,
    provider: EdgeProvider,
    edges: &mut Vec<StoredEdge>,
) -> Result<(), RiftError> {
    let Some(file) = reads.index().file(path) else {
        return Ok(());
    };
    let index = LineIndex::new(file.source());
    let start = index.byte_offset(encoding, range.start)? as u64;
    let end = index.byte_offset(encoding, range.end)? as u64;
    let unit = rift_syntax::DocumentPlacement::project_path(path)?;
    // An engine can name the implementing type of an `impl` header where the stored edge
    // occurs at the trait: both lie in the header of the same `impl` item.
    let header = file
        .enclosing_symbol(start, end)
        .filter(|symbol| symbol.kind == "impl_item");
    for edge in reads
        .edges_at(target, TraversalDirection::In)?
        .list()
        .into_iter()
        .filter(|edge| edge.kind() == kind && edge.occurrence().unit() == unit.unit())
    {
        let occurrence = edge.occurrence().range();
        let same_header = header.is_some_and(|header| {
            file.enclosing_symbol(occurrence.start(), occurrence.end())
                .is_some_and(|owner| std::ptr::eq(owner, header))
        });
        if same_header || (start <= occurrence.start() && occurrence.end() <= end) {
            let mut edge = edge.to_protocol();
            edge.provider = provider;
            edge.derivation = EdgeDerivation::Resolution;
            edges.push(edge);
        }
    }
    Ok(())
}
