//! Search pages carrying the shared read hit model.

use crate::generated::Warning;
use rift_protocol::{read::SearchHit, symbol_read::CapturedView};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

/// One global search page from an immutable captured view.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct PackageSearchPage {
    /// Ordered symbol and documentation results.
    pub items: Vec<SearchHit>,
    /// Page counts for the selected answer list.
    pub pagination: rift_protocol::read::Pagination,
    /// The indexed revision this answer read.
    pub revision: String,
    /// Warnings attached to this page.
    pub warnings: Vec<Warning>,
    /// Analyzer revision shared by this view.
    pub analyzer_revision: String,
    /// Corpus revision shared by this view.
    pub corpus_revision: String,
    /// Documentation revision shared by this view when documentation is selected.
    pub documentation_revision: Option<String>,
    /// Original captured view and expiry, including for an empty page.
    pub view: CapturedView,
    /// Additional page metadata.
    #[serde(flatten)]
    pub additional_properties: HashMap<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::{PackageSearchPage, SearchHit};
    use rift_protocol::read::SearchHitTarget;
    use serde_json::{Value, json};

    fn runtime_hit() -> Value {
        json!({"hit": {"target": "symbol", "symbol": {
            "fqdn": "rift://symbol/stdlib/node/~/javascript/fs/readFile",
            "language": "javascript", "name": "readFile", "kind": "function",
            "origin": {"location": "stdlib", "source_kind": "authored",
                "runtime": {"runtime": "node", "version": "26.11.1"}}
        }}})
    }

    #[test]
    fn source_less_runtime_retains_canonical_object_without_physical_fields() {
        let hit: SearchHit = serde_json::from_value(runtime_hit()).expect("runtime fixture");
        assert!(hit.distance.is_none());
        assert!(hit.unit.is_none());
        assert!(hit.path.is_none());
        assert!(hit.range.is_none());
        assert!(hit.line.is_none());
        assert!(hit.source.is_none());
        let SearchHitTarget::Symbol { symbol } = hit.hit else {
            panic!("symbol target");
        };
        assert_eq!(symbol.name, "readFile");
        assert!(symbol.origin.package.is_none());
        assert_eq!(
            symbol.fqdn.expect("canonical identity").as_str().to_owned(),
            "rift://symbol/stdlib/node/~/javascript/fs/readFile"
        );
    }

    #[test]
    fn source_less_traversal_retains_shared_edge_path() {
        let mut value = runtime_hit();
        value["distance"] = json!(1);
        value["traversal_path"] = json!([{
            "direction": "out",
            "edge": {
                "from": "rift://symbol/stdlib/node/~/javascript/fs/open",
                "to": "rift://symbol/stdlib/node/~/javascript/fs/readFile",
                "kind": "call", "kinds": ["calls"], "providers": ["static"], "derivation": "resolution"
            }
        }]);
        let expected: rift_protocol::read::SearchHit =
            serde_json::from_value(value.clone()).expect("shared traversal fixture");
        let hit: SearchHit = serde_json::from_value(value).expect("traversal fixture");
        assert_eq!(hit, expected);
        assert_eq!(hit.distance, Some(1));
        assert_eq!(hit.traversal_path.expect("edge path").len(), 1);
        assert!(hit.unit.is_none());
        assert!(hit.range.is_none());
    }

    #[test]
    fn malformed_shared_hit_refuses_missing_target() {
        for hit in [Value::Null, json!({}), json!({"target":"documentation"})] {
            assert!(serde_json::from_value::<SearchHit>(json!({"hit":hit})).is_err());
        }
    }

    #[test]
    fn shared_hit_preserves_ranking_fields() {
        let mut value = runtime_hit();
        value["matched_by"] = json!(["name", "signature"]);
        let hit: SearchHit = serde_json::from_value(value).expect("shared ranking evidence");
        assert_eq!(
            hit.matched_by,
            [
                rift_protocol::read::MatchedField::Name,
                rift_protocol::read::MatchedField::Signature
            ]
        );
    }

    #[test]
    fn empty_page_requires_original_captured_view() {
        let mut value = json!({"items": [], "warnings": [], "pagination":{"page":1,"pages":0,"max_results":10,"total":0}, "revision":"corpus",
            "analyzer_revision": "analyzer", "corpus_revision": "corpus"});
        assert!(serde_json::from_value::<PackageSearchPage>(value.clone()).is_err());
        value["view"] = json!({"id": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "expires_at": "2026-10-10T12:00:00Z"});
        let page: PackageSearchPage = serde_json::from_value(value).expect("captured page");
        assert!(page.items.is_empty());
        assert_eq!(page.view.expires_at, "2026-10-10T12:00:00Z");
    }
}
