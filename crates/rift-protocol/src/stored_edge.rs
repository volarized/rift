//! Stored producer rows, before read projection.

use crate::read::{
    EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, Extensions, SourceAddress, SourceUnitSpan,
    SymbolFqdn,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// One producer row retained in a package publication.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::declare_edge_empty_defaults)]
pub struct StoredEdge {
    /// The symbol the edge starts at.
    pub from: SymbolFqdn,
    /// What the edge is in this provider's vocabulary, such as `import`, `use`, or
    /// `implements`.
    pub kind: ExactKind,
    /// Portable classification, so a query for `imports` finds local kinds such as `import`
    /// and `use` alike.
    #[schemars(length(min = 1))]
    pub kinds: Vec<EdgeKind>,
    /// The symbol the edge points at. One Rift cannot read carries the `external` origin;
    /// the edge is the same either way.
    pub to: SymbolFqdn,
    /// Exact physical occurrence when this edge was read from source, independent of
    /// whether the provider supplied a source syntax element.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<SourceUnitSpan>,
    /// The exact target contribution established by the resolver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_source: Option<SourceUnitSpan>,
    /// The package or runtime release selected for the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_revision: Option<crate::revision::Revision>,
    /// Which analysis produced this edge.
    pub provider: EdgeProvider,
    /// How this edge was established.
    pub derivation: EdgeDerivation,
    /// How likely a `heuristic` edge is to hold, from 0 to 1. Absent for any other
    /// derivation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 1))]
    pub confidence: Option<f64>,
    /// The external producer that emitted the edge, named by a package publication that
    /// carries its facts. Absent for an edge Rift's own analysis produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<crate::producer::FactProducer>,
    /// Edge facts the model has no field for, namespaced by the provider that emitted them.
    /// Absent when empty.
    #[serde(default, skip_serializing_if = "Extensions::is_empty")]
    pub extensions: Extensions,
}

const fn provider_rank(provider: EdgeProvider) -> u8 {
    match provider {
        EdgeProvider::Static => 0,
        EdgeProvider::Engine => 1,
        EdgeProvider::Lsp => 2,
    }
}

impl From<StoredEdge> for crate::read::Edge {
    fn from(edge: StoredEdge) -> Self {
        Self {
            from: edge.from,
            kind: edge.kind,
            kinds: edge.kinds,
            to: edge.to,
            occurrence: edge.occurrence,
            target_source: edge.target_source,
            target_revision: edge.target_revision,
            providers: std::collections::BTreeSet::from([edge.provider]),
            derivation: edge.derivation,
            confidence: edge.confidence,
            producer: edge.producer,
            extensions: edge.extensions,
        }
    }
}

impl StoredEdge {
    /// The one order a publication keeps its edges in: `from`, `to`, `kind`, occurrence unit
    /// and range (an edge with no occurrence first), target revision and target contribution,
    /// `provider` (static analysis, then an
    /// embedded engine, then a language server), `derivation`, `kinds`, `confidence` (absent
    /// first), then `producer` (absent first). Two edges equal under it differ in their
    /// `extensions` alone.
    #[must_use]
    pub fn stored_order(&self, other: &Self) -> std::cmp::Ordering {
        fn span(edge: &StoredEdge) -> Option<(&SourceAddress, u64, u64)> {
            edge.occurrence
                .as_ref()
                .map(|span| (&span.unit, span.range.start, span.range.end))
        }
        (&self.from, &self.to, &self.kind)
            .cmp(&(&other.from, &other.to, &other.kind))
            .then_with(|| span(self).cmp(&span(other)))
            .then_with(|| self.target_revision.cmp(&other.target_revision))
            .then_with(|| self.target_source.cmp(&other.target_source))
            .then_with(|| provider_rank(self.provider).cmp(&provider_rank(other.provider)))
            .then_with(|| self.derivation.cmp(&other.derivation))
            .then_with(|| self.kinds.cmp(&other.kinds))
            .then_with(|| match (self.confidence, other.confidence) {
                (Some(left), Some(right)) => left.total_cmp(&right),
                (left, right) => left.is_some().cmp(&right.is_some()),
            })
            .then_with(|| self.producer.cmp(&other.producer))
    }

    /// Projects bounded producer rows into merged read edges before paging.
    /// `include.providers` attaches each edge's sorted producer set.
    #[must_use]
    pub fn project(
        rows: impl IntoIterator<Item = Self>,
        include: crate::edge_read::EdgeInclude,
    ) -> Vec<crate::read::Edge> {
        let mut edges = crate::read::Edge::merged(rows.into_iter().map(Into::into));
        if !include.providers {
            for edge in &mut edges {
                edge.providers.clear();
            }
        }
        edges
    }
}

#[cfg(test)]
mod tests {
    use super::StoredEdge;
    use crate::edge_read::EdgeInclude;
    use crate::read::EdgeProvider;
    use serde_json::json;

    fn row(provider: EdgeProvider) -> StoredEdge {
        serde_json::from_value(json!({
            "from": "rift://symbol/local/~/rust/app/caller",
            "kind": "calls", "kinds": ["calls"],
            "to": "rift://symbol/local/~/rust/app/callee",
            "occurrence": {"unit": "rift://source?namespace=local&path=src/lib.rs", "range": {"start": 10, "end": 16}},
            "provider": provider, "derivation": "resolution"
        })).expect("stored producer row")
    }

    #[test]
    fn three_analyses_merge_and_providers_are_requested_only() {
        let rows = [
            EdgeProvider::Static,
            EdgeProvider::Lsp,
            EdgeProvider::Engine,
            EdgeProvider::Static,
        ]
        .map(row);
        let default = StoredEdge::project(rows.clone(), EdgeInclude::default());
        assert_eq!(default.len(), 1);
        let value = serde_json::to_value(&default[0]).expect("read edge");
        assert!(value.get("provider").is_none());
        assert!(value.get("providers").is_none());
        let included = StoredEdge::project(
            rows.clone(),
            EdgeInclude {
                providers: true,
                ..EdgeInclude::default()
            },
        );
        assert_eq!(included.len(), 1);
        let value = serde_json::to_value(&included[0]).expect("read edge");
        assert_eq!(value["providers"], json!(["engine", "lsp", "static"]));
        assert!(value.get("provider").is_none());
        for stored in rows {
            let value = serde_json::to_value(&stored).expect("stored edge");
            assert!(value.get("provider").is_some());
            assert!(value.get("providers").is_none());
            assert_eq!(
                serde_json::from_value::<StoredEdge>(value).expect("unchanged row format"),
                stored
            );
        }
    }

    #[test]
    fn one_use_can_select_distinct_target_releases() {
        let mut first = row(EdgeProvider::Static);
        first.to =
            crate::identity::SymbolFqdn::parse("rift://symbol/cargo/beacon/~/rust/beacon#open")
                .expect("package symbol");
        first.target_revision = Some(
            crate::revision::Revision::parse("rift://revision/cargo/beacon@1.2.0")
                .expect("first release"),
        );
        let mut richer = first.clone();
        richer.provider = EdgeProvider::Lsp;
        richer.target_source = Some(
            serde_json::from_value(json!({
                "unit": "rift://source?namespace=cargo&package=beacon&path=src/lib.rs",
                "range": { "start": 60, "end": 84 }
            }))
            .expect("target contribution"),
        );
        let mut second = first.clone();
        second.target_revision = Some(
            crate::revision::Revision::parse("rift://revision/cargo/beacon@2.0.0")
                .expect("second release"),
        );
        let projected = StoredEdge::project(
            [first, richer.clone(), second.clone()],
            EdgeInclude {
                providers: true,
                ..EdgeInclude::default()
            },
        );
        assert_eq!(projected.len(), 2);
        assert_eq!(projected[0].target_source, richer.target_source);
        assert_eq!(projected[0].target_revision, richer.target_revision);
        assert_eq!(
            projected[0].providers,
            std::collections::BTreeSet::from([EdgeProvider::Lsp, EdgeProvider::Static])
        );
        assert_eq!(projected[1].target_revision, second.target_revision);
        assert!(projected[1].target_source.is_none());
        let id = |edge| {
            crate::edge_read::EdgeRecordId::derive(
                crate::edge_read::EdgeRecordIdentity::edge(edge),
                "analyzer",
                "corpus",
            )
        };
        assert_ne!(id(&projected[0]), id(&projected[1]));
        assert!(
            projected
                .iter()
                .all(crate::read::Edge::has_valid_target_evidence)
        );
    }

    #[test]
    fn merge_keeps_each_identity_member_and_empty_input() {
        assert!(StoredEdge::project([], EdgeInclude::default()).is_empty());
        let original = row(EdgeProvider::Static);
        let mut rows = vec![original.clone(); 5];
        rows[1].from = original.to.clone();
        rows[2].to = original.from.clone();
        rows[3].kind.0 = "references".to_owned();
        rows[4]
            .occurrence
            .as_mut()
            .expect("physical occurrence")
            .range
            .start += 1;
        let projected = StoredEdge::project(rows, EdgeInclude::default());
        assert_eq!(projected.len(), 5);
        let pagination = crate::read::Pagination::new(2, 1, projected.len() as u64);
        assert_eq!(pagination.total, 5);
        assert_eq!(pagination.pages, 5);
    }
}
