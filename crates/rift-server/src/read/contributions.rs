//! The declarations of one symbol, with exact source and syntax structure.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use rift_core::ProjectPath as CoreProjectPath;
use rift_error::{RiftError, errors};
use rift_index::{IndexedFile, SymbolMatch, WorkspaceIndex, WorkspaceSymbolView};
use rift_protocol::read::{
    Extensions, SOURCE_READ_BYTES_MAX, SourceUnitSpan, SymbolFqdn, SyntaxElement,
};
use rift_syntax::{ByteRange, SyntaxDocument, SyntaxHolder, SyntaxPlace};

/// The symbol each declaration of one file binds, in the file's symbol order.
pub(crate) type DeclarationAddresses = [Option<SymbolFqdn>];

/// One page of an answer's contributions and its complete result count.
#[derive(Debug)]
pub(crate) struct ContributionsPage {
    /// The symbol whose declarations hold the contributions.
    pub(crate) symbol: SymbolFqdn,
    /// Declarations of this page, in binding order.
    pub(crate) declarations: Vec<rift_protocol::contributions_read::ContributionDeclaration>,
    /// Total declarations of this symbol.
    pub(crate) total: usize,
}

/// Bounds one page of a read: its declaration count and its source bytes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PageBounds {
    /// Most contributions in one page.
    pub(crate) contributions_max: usize,
    /// Most source bytes the contributions of one page carry together.
    pub(crate) source_bytes_max: u64,
}

/// The index a `contributions` read resolves contributions against: the current publication or a captured
/// view of one.
pub(crate) trait ContributionIndex {
    /// The held file at `path` parsed again with its syntax element table.
    fn reparsed(&self, path: &CoreProjectPath) -> Result<Option<SyntaxDocument>, RiftError>;
    /// The established symbol of the declaration at `position` of `path`'s symbols.
    fn address(
        &self,
        path: &CoreProjectPath,
        position: usize,
    ) -> Result<Option<SymbolFqdn>, RiftError>;
    /// A bounded page of declarations and the complete binding count.
    fn bindings(
        &self,
        key: &rift_protocol::identity::SymbolFqdn,
        offset: usize,
    ) -> Result<(Vec<SymbolMatch<'_>>, usize), RiftError>;
}

impl ContributionIndex for WorkspaceIndex {
    fn reparsed(&self, path: &CoreProjectPath) -> Result<Option<SyntaxDocument>, RiftError> {
        self.syntax(path)
    }

    fn address(
        &self,
        path: &CoreProjectPath,
        position: usize,
    ) -> Result<Option<SymbolFqdn>, RiftError> {
        self.symbol_fqdn_at(path, position)
    }

    fn bindings(
        &self,
        key: &rift_protocol::identity::SymbolFqdn,
        offset: usize,
    ) -> Result<(Vec<SymbolMatch<'_>>, usize), RiftError> {
        self.contributions_by_identity_page(key, offset, self.limits().results_max())
    }
}

impl ContributionIndex for WorkspaceSymbolView {
    fn reparsed(&self, path: &CoreProjectPath) -> Result<Option<SyntaxDocument>, RiftError> {
        self.syntax(path)
    }

    fn address(
        &self,
        path: &CoreProjectPath,
        position: usize,
    ) -> Result<Option<SymbolFqdn>, RiftError> {
        Ok(self.symbol_fqdn_at(path, position).cloned())
    }

    fn bindings(
        &self,
        key: &rift_protocol::identity::SymbolFqdn,
        offset: usize,
    ) -> Result<(Vec<SymbolMatch<'_>>, usize), RiftError> {
        self.contributions_by_identity_page(key, offset, self.results_max())
    }
}

/// One file's parse with every syntax element placed in its declaration or unit.
pub(crate) struct PlacedDocument {
    document: SyntaxDocument,
    places: Vec<SyntaxPlace>,
}

impl PlacedDocument {
    /// Places the syntax elements of `document`, whose declarations at each position of its symbols
    /// carry the address `declarations` names; a declaration without one holds no syntax elements.
    pub(crate) fn new(document: SyntaxDocument, declarations: &DeclarationAddresses) -> Self {
        let places = document.syntax_element_places(|position, _| {
            declarations.get(position).is_some_and(Option::is_some)
        });
        Self { document, places }
    }

    /// Parses the held file at `path` again and places its syntax elements against `index`, refused
    /// when the index holds no parse of the file.
    pub(crate) fn of(
        index: &impl ContributionIndex,
        path: &CoreProjectPath,
    ) -> Result<Self, RiftError> {
        let document = index.reparsed(path)?.ok_or_else(|| {
            errors::server::read_unavailable()
                .operation("contributions")
                .detail(format!("the index holds no parse of {}", path.as_str()))
                .error()
        })?;
        let declarations = (0..document.symbols().len())
            .map(|position| index.address(path, position))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::new(document, &declarations))
    }

    fn source_bytes(&self, position: usize) -> u64 {
        self.held_by(SyntaxHolder::Declaration(position))
            .fold(0_u64, |total, (element, _)| {
                total.saturating_add(element.range.end.saturating_sub(element.range.start))
            })
    }

    fn declaration(
        &self,
        file: &IndexedFile,
        position: usize,
    ) -> Option<rift_protocol::contributions_read::ContributionDeclaration> {
        let span = SourceUnitSpan {
            unit: super::file_id(file.path()),
            range: super::text_range(self.document.symbols().get(position)?.item_range),
        };
        let syntax: Vec<_> = self
            .held_by(SyntaxHolder::Declaration(position))
            .map(|(element, place)| {
                wire(
                    file,
                    element.kind,
                    element.range,
                    (&span, place.index, place.parent),
                )
            })
            .collect();
        let root = syntax.first()?;
        Some(rift_protocol::contributions_read::ContributionDeclaration {
            span,
            kind: root.kind.clone(),
            source: rift_protocol::read::SourceExcerpt {
                span: rift_protocol::read::SourceUnitSpan {
                    unit: root.unit.clone(),
                    range: root.range.clone(),
                },
                text: root.source.clone(),
            },
            regions: root.regions.clone(),
            syntax,
        })
    }

    /// The syntax elements `holder` holds, in pre-order, with their places.
    fn held_by(
        &self,
        holder: SyntaxHolder,
    ) -> impl Iterator<Item = (&rift_syntax::SyntaxElement, SyntaxPlace)> {
        self.document
            .syntax_elements()
            .iter()
            .zip(self.places.iter().copied())
            .filter(move |(_, place)| place.holder == holder)
    }
}

fn relative_singleton_binding<'index>(
    index: &'index WorkspaceIndex,
    key: &rift_protocol::identity::SymbolFqdn,
) -> Option<(&'index IndexedFile, usize)> {
    let (_, binding) = index.exact_relative_singleton(key)?;
    let path = CoreProjectPath::new(binding.path?.0).ok()?;
    let file = index.file(&path)?;
    let position = file.syntax().symbols().iter().position(|symbol| {
        symbol.item_range.start == binding.range.start && symbol.item_range.end == binding.range.end
    })?;
    Some((file, position))
}

/// First page of a symbol whose full physical declaration is established in one file.
pub(crate) fn direct_singleton_page(
    index: &WorkspaceIndex,
    id: &SymbolFqdn,
    bounds: PageBounds,
) -> Result<Option<ContributionsPage>, RiftError> {
    let Some((file, position)) =
        relative_singleton_binding(index, id).or_else(|| index.exact_rust_contribution_binding(id))
    else {
        return Ok(None);
    };
    let path = file.path();
    let Some(established) = index.file_declarations_established(path) else {
        return Ok(None);
    };
    let Some(document) = index.syntax(path)? else {
        return Ok(None);
    };
    if document.symbols().len() != established.len() {
        return Ok(None);
    }
    let addresses = document
        .syntax_element_places(|position, _| established.get(position).copied().unwrap_or(false));
    let placed = PlacedDocument {
        document,
        places: addresses,
    };
    let source_bytes = placed.source_bytes(position);
    if source_bytes > bounds.source_bytes_max || source_bytes > SOURCE_READ_BYTES_MAX {
        return Ok(None);
    }
    let declarations = placed.declaration(file, position).into_iter().collect();
    rift_tracing::debug!(
        component = "index",
        operation = "read.contributions.current_direct",
        language = file.syntax().language().name.as_str(),
        "read current contributions from the admitted file"
    );
    Ok(Some(ContributionsPage {
        symbol: id.clone(),
        declarations,
        total: 1,
    }))
}

/// One page of declarations. Each parsed file is reused within this page.
/// A declaration's syntax tree stays with its source when the page reaches its bound.
pub(crate) fn symbol_page(
    index: &impl ContributionIndex,
    id: &SymbolFqdn,
    offset: usize,
    bounds: PageBounds,
) -> Result<Option<ContributionsPage>, RiftError> {
    let (mut bindings, total) = index.bindings(id, offset)?;
    for _ in 0..bounds.contributions_max {
        if bindings.len() >= bounds.contributions_max
            || offset.saturating_add(bindings.len()) >= total
        {
            break;
        }
        let (next, _) = index.bindings(id, offset.saturating_add(bindings.len()))?;
        if next.is_empty() {
            break;
        }
        bindings.extend(next);
    }
    if total == 0 {
        return Ok(None);
    }
    let mut documents: BTreeMap<&CoreProjectPath, PlacedDocument> = BTreeMap::new();
    let mut declarations = Vec::new();
    let mut source_bytes = 0_u64;
    for matched in bindings.iter().take(bounds.contributions_max) {
        let path = matched.file.path();
        let placed = match documents.entry(path) {
            Entry::Occupied(parsed) => parsed.into_mut(),
            Entry::Vacant(unparsed) => unparsed.insert(PlacedDocument::of(index, path)?),
        };
        let Some(position) = matched
            .file
            .syntax()
            .symbols()
            .iter()
            .position(|symbol| std::ptr::eq(symbol, matched.symbol))
        else {
            continue;
        };
        let bytes = placed.source_bytes(position);
        if source_bytes.saturating_add(bytes) > bounds.source_bytes_max {
            return errors::server::read_unavailable().operation("contributions")
                .detail("the page's syntax source exceeds the accepted source byte bound; reduce max_results").fail();
        }
        if bytes > SOURCE_READ_BYTES_MAX {
            return errors::server::read_unavailable()
                .operation("contributions")
                .detail("the declaration's syntax source exceeds the accepted source byte bound")
                .fail();
        }
        source_bytes = source_bytes.saturating_add(bytes);
        if let Some(declaration) = placed.declaration(matched.file, position) {
            declarations.push(declaration);
        }
    }
    Ok(Some(ContributionsPage {
        symbol: id.clone(),
        declarations,
        total,
    }))
}

/// The wire syntax element of `kind` spanning `range` in `file`, at its place.
fn wire(
    file: &IndexedFile,
    kind: &'static str,
    range: ByteRange,
    (contribution, index, parent): (&SourceUnitSpan, usize, Option<usize>),
) -> SyntaxElement {
    SyntaxElement {
        contribution: Some(contribution.clone()),
        index: wire_count(index),
        unit: super::file_id(file.path()),
        language: file.syntax().language().clone(),
        kind: super::wire_kind(kind),
        kinds: super::language_provider(file.syntax().language()).syntax_element_kinds(kind),
        range: super::text_range(range),
        source: excerpt(file.source(), range),
        regions: Vec::new(),
        parent: parent.map(wire_count),
        extensions: Extensions(BTreeMap::new()),
    }
}

/// A position or count on the wire. Syntax element tables are bounded far below `u64::MAX`.
fn wire_count(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

/// The bytes `range` spans in `source`, which the range was minted from.
fn excerpt(source: &str, range: ByteRange) -> String {
    usize::try_from(range.start)
        .ok()
        .zip(usize::try_from(range.end).ok())
        .and_then(|(start, end)| source.get(start..end))
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
mod tests;
