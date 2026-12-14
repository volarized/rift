pub use rift_analysis::{EDGES_MAX, Edge, EdgeStore};

mod occurrences;

/// Claims of language engines and servers for one read, with the coverage each established.
#[derive(Clone, Debug, Default)]
pub struct ProviderClaims {
    /// Admitted engine declarations with their established candidate identity and facts.
    pub contributions: Vec<rift_provider::CandidateContribution>,
    /// Original rows, each at its physical occurrence.
    pub rows: Vec<rift_protocol::index::StoredEdge>,
    /// Whether each provider answered every selected declaration.
    pub coverage: std::collections::BTreeMap<rift_protocol::read::EdgeProvider, bool>,
}

impl crate::WorkspaceIndex {
    /// Reads admitted occurrence records through this publication's selected candidate members.
    ///
    /// # Errors
    /// Returns candidate metadata failures; selection and coverage failures remain typed outcomes.
    pub fn occurrence_read(
        &self,
        publication: &rift_provider::OccurrencePublication,
        context: &rift_protocol::context::LocalContext,
        request: &rift_provider::OccurrenceSelection,
    ) -> Result<
        Result<rift_provider::OccurrenceRead, rift_protocol::symbol_read::SymbolUnavailableReason>,
        rift_error::RiftError,
    > {
        let catalog = self.symbol_candidates(&request.symbol.fqdn)?;
        let evidence = match self.occurrence_evidence() {
            Ok(evidence) => evidence,
            Err(reason) => return Ok(Err(reason)),
        };
        Ok(publication.read(&catalog, context, &evidence, request))
    }
}

impl crate::WorkspaceIndex {
    /// Captures analyzer, tree and admitted provider generation for an occurrence publication.
    ///
    /// # Errors
    /// Refuses a revision label beyond the shared publication evidence bound.
    pub fn occurrence_evidence(
        &self,
    ) -> Result<
        rift_protocol::context::PublicationEvidence,
        rift_protocol::symbol_read::SymbolUnavailableReason,
    > {
        let corpus = format!(
            "{}:{}",
            self.tree_revision(),
            self.normalized_graph().index_revision().get()
        );
        rift_protocol::context::PublicationEvidence::new(&rift_analysis::analyzer_digest(), &corpus)
            .map_err(|_| rift_protocol::symbol_read::SymbolUnavailableReason::ResultBound)
    }
}

#[cfg(test)]
mod tests {
    use super::EdgeStore;

    #[test]
    fn a_real_workspace_fixture_yields_no_edge() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        std::fs::create_dir(directory.path().join("src"))?;
        std::fs::write(
            directory.path().join("src/lib.rs"),
            "pub fn alpha() {}\npub fn beta() { alpha(); }\n",
        )?;
        let index = crate::WorkspaceIndex::build(
            directory.path(),
            crate::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )?;

        assert!(index.edges().is_empty());
        assert!(index.edges().is_complete());
        let edges: &EdgeStore = index.edges();
        assert_eq!(edges.dropped_edges(), 0);
        Ok(())
    }
}
