use super::*;
use rift_protocol::symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult};

#[derive(Debug, PartialEq, serde::Serialize)]
pub(super) struct SyntaxPage {
    pub fqdn: SymbolFqdn,
    pub declarations: Vec<rift_protocol::contributions_read::ContributionDeclaration>,
    pub pagination: Pagination,
    pub revision: Revision,
    pub warnings: Vec<ReadWarning>,
}

pub(super) fn read(
    reads: &ReadService,
    id: &SymbolFqdn,
    page: u64,
    max_results: u64,
    revision: Option<Revision>,
) -> Result<SyntaxPage, RiftError> {
    let request = SymbolCandidatesParams {
        fqdn: rift_analysis::PackageAnalyzer::owner_address(id)?,
        page,
        max_results,
        revision,
        source: None,
        binding: None,
        include: BTreeSet::default(),
    };
    let SymbolCandidatesResult::Candidates {
        candidates,
        pagination,
        ..
    } = reads.symbol_candidates(&request, &reads.local_context()?)?
    else {
        return errors::server::read_symbol_not_found()
            .fqdn(id.as_str())
            .fail();
    };
    let mut remaining = rift_protocol::read::SOURCE_READ_BYTES_MAX;
    let sources = candidates
        .into_iter()
        .flat_map(|candidate| candidate.sources)
        .map(|source| source.uri)
        .collect::<Vec<_>>();
    let declarations = reads.selected_source_syntax(&sources, &mut remaining)?;
    Ok(SyntaxPage {
        fqdn: id.clone(),
        declarations,
        pagination,
        revision: reads.served_revision()?,
        warnings: reads.revisions.warnings(),
    })
}
