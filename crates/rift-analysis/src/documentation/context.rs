//! Exact-symbol documentation context, loaded after symbol pagination.

use rift_protocol::documentation::{
    DocumentationContentIdentity, DocumentationContext, DocumentationHit,
    DocumentationReferenceHit, DocumentationStage, DocumentationWarning, DocumentationWarningKind,
};
use rift_protocol::read::SymbolFqdn;

use super::DocumentationCollection;

/// Reads documentation by exact declaration identity from the published reverse index.
///
/// Every reference to the symbol is returned with its whole excerpt. Missing or unreadable
/// captured content leaves metadata intact and emits one typed warning per source.
/// The callback reads already-captured content; this function performs no source acquisition.
#[must_use]
pub fn documentation_context<'content>(
    collection: &DocumentationCollection,
    symbol: &SymbolFqdn,
    mut content: impl FnMut(&DocumentationContentIdentity) -> Option<&'content str>,
) -> DocumentationContext {
    let mut result = DocumentationContext {
        documentation_revision: collection.index().documentation_revision.clone(),
        references: Vec::new(),
        warnings: Vec::new(),
    };
    for reference in collection.references_to(symbol) {
        let Some(block) = collection.block(&reference.block) else {
            continue;
        };
        let Some(source) = collection.source(&block.source) else {
            continue;
        };
        let excerpt = read_excerpt(content(&block.source), block, &mut result);
        result.references.push(DocumentationReferenceHit {
            reference: reference.clone(),
            documentation: DocumentationHit {
                block: block.clone(),
                source: source.clone(),
                documentation_revision: result.documentation_revision.clone(),
            },
            excerpt,
        });
    }
    result
}

fn read_excerpt(
    content: Option<&str>,
    block: &rift_protocol::documentation::DocumentationBlock,
    result: &mut DocumentationContext,
) -> Option<String> {
    let Some(content) = content else {
        warn(
            result,
            &block.source,
            DocumentationWarningKind::SourceUnavailable,
        );
        return None;
    };
    let Ok(exact) = super::input::slice(content, &block.range) else {
        warn(
            result,
            &block.source,
            DocumentationWarningKind::SourceUnavailable,
        );
        return None;
    };
    Some(exact.to_owned())
}

fn warn(
    result: &mut DocumentationContext,
    source: &DocumentationContentIdentity,
    kind: DocumentationWarningKind,
) {
    if let Some(warning) = result
        .warnings
        .iter_mut()
        .find(|warning| warning.source == *source && warning.kind == kind)
    {
        warning.count += 1;
        return;
    }
    result.warnings.push(DocumentationWarning {
        source: source.clone(),
        stage: DocumentationStage::Index,
        kind,
        count: 1,
    });
}
