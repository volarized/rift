mod occurrences;
pub use occurrences::{AddressChoices, OccurrenceFlowEvidence, PublicationEnd, produces_calls};

/// Claims of language engines and servers for one read, with the coverage each established.
#[derive(Clone, Debug, Default)]
pub struct ProviderClaims {
    /// Refusals of individual requests by running language servers.
    pub refusals: std::collections::BTreeSet<String>,
    /// Original rows, each at its physical occurrence.
    pub rows: Vec<rift_protocol::index::StoredEdge>,
    /// Whether each provider answered every selected declaration.
    pub coverage: std::collections::BTreeMap<rift_protocol::read::EdgeProvider, bool>,
    /// Installed declarations that an earlier answer named and whose files are unchanged. Each
    /// exists, also where no row reaches it.
    pub declared: Vec<(
        rift_protocol::identity::SymbolAddress,
        rift_protocol::identity::SourceAddress,
    )>,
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
        let catalog = self.symbol_candidates(&request.symbol)?;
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
    /// Refuses, as a corrupt publication, a revision label beyond the shared publication
    /// evidence bound.
    pub fn occurrence_evidence(
        &self,
    ) -> Result<
        rift_protocol::context::PublicationEvidence,
        rift_protocol::symbol_read::SymbolUnavailableReason,
    > {
        let corpus = format!(
            "{}:{}",
            self.tree_revision(),
            self.own_graph().index_revision().get()
        );
        rift_protocol::context::PublicationEvidence::new(
            &rift_analysis::analyzer_revision().0,
            &corpus,
        )
        .map_err(|_| rift_protocol::symbol_read::SymbolUnavailableReason::CorruptPublication)
    }
}

#[cfg(test)]
mod tests {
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

        assert_eq!(index.static_uses().count(), 0);
        Ok(())
    }
}
