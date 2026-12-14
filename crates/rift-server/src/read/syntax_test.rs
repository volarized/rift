use super::*;
use rift_protocol::symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult};

#[derive(Debug, PartialEq, serde::Serialize)]
pub(super) struct SyntaxPage {
    revision: Revision,
    sources: Vec<rift_protocol::source_bytes::SourceRead>,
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
    let SymbolCandidatesResult::Candidates { candidates, .. } =
        reads.symbol_candidates(&request, &reads.local_context()?)?
    else {
        return errors::server::read_symbol_not_found()
            .fqdn(id.as_str())
            .fail();
    };
    let mut sources = Vec::new();
    for source in candidates
        .into_iter()
        .flat_map(|candidate| candidate.sources)
    {
        let path = super::source_bytes::publication_path(&source.uri)?;
        sources.push(
            reads
                .publication_source(&path, source.uri.range().cloned().expect("candidate range"))?,
        );
    }
    Ok(SyntaxPage {
        revision: reads.served_revision()?,
        sources,
    })
}
