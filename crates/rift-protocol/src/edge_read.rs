//! Complete adjacency acquired through the existing global search operation.

use crate::read::{
    Edge, EdgeKind, PackageIdentity, RuntimeIdentity, SourceAddress, SourceUnitSpan, Symbol,
    SymbolFqdn, TraversalDirection,
};
use crate::symbol_read::{CapturedView, CapturedViewId, SymbolContribution, SymbolFqdns};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Default canonical subjects in one raw adjacency batch, before accepted policy applies.
pub const EDGE_IDS_MAX: usize = 64;

/// Positive count bounds for one raw edge operation.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeBounds {
    /// Most symbol FQDNs one request's `fqdn` names.
    #[schemars(range(min = 1))]
    pub max_ids: u64,
    /// Most selected kinds in one request.
    #[schemars(range(min = 1))]
    pub max_kinds: u64,
    /// Most edge projections in one group.
    #[schemars(range(min = 1))]
    pub max_edges: u64,
    /// Most occurrence projections in one group.
    #[schemars(range(min = 1))]
    pub max_occurrences: u64,
    /// Most original symbol records in one page.
    #[schemars(range(min = 1))]
    pub max_symbols: u64,
    /// Most original source units in one page.
    #[schemars(range(min = 1))]
    pub max_sources: u64,
}

/// One edge operation the reader establishes from its existing collected facts.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeFeature {
    /// Supported direction relative to each selected subject.
    pub direction: TraversalDirection,
    /// Kinds whose complete selected-domain reads the reader supports.
    #[schemars(length(min = 1))]
    #[schemars(extend("uniqueItems" = true))]
    pub kinds: Vec<EdgeKind>,
    /// Accepted count bounds for this operation. Absence does not establish raw read support.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds: Option<EdgeBounds>,
}

/// Length of an edge record identity, in lowercase hex characters.
pub const EDGE_RECORD_ID_HEX_LEN: usize = 8;

/// Short stable identity of one merged edge or physical usage.
///
/// The identity is the first four bytes, as eight lowercase hex characters, of the SHA-256
/// digest of the record's [`EdgeRecordIdentity`] and its publication revisions. The same
/// record therefore carries the same identity in every answer and page.
///
/// A page producer derives an edge record's identity with
/// `EdgeRecordId::derive(EdgeRecordIdentity::edge(&record.edge), &page.analyzer_revision,
/// &page.corpus_revision)` and a usage's with `EdgeRecordIdentity::usage(&record.occurrence)`
/// in place of the edge identity. A usage's `edge` is the derived identity of the edge it
/// links.
///
/// Eight hex characters can collide between distinct records, so readers never decide
/// correctness or budgets by this identity; they key records by their content.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct EdgeRecordId(String);

impl<'de> Deserialize<'de> for EdgeRecordId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if !edge_record_id_is_valid(&value) {
            return Err(serde::de::Error::custom("invalid edge record identity"));
        }
        Ok(Self(value))
    }
}

impl JsonSchema for EdgeRecordId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "EdgeRecordId".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": EDGE_RECORD_ID_HEX_LEN,
            "maxLength": EDGE_RECORD_ID_HEX_LEN,
            "pattern": "^[0-9a-f]{8}$",
            "description": "Stable identity of one merged edge or physical usage: 8 lowercase hex characters of a SHA-256 digest of the record's source, kind, target, physical location, target release and publication revisions. The same record has the same identity in every answer and page."
        })
    }
}

/// The stable facts of one record that its [`EdgeRecordId`] is derived from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EdgeRecordIdentity<'a> {
    /// One merged edge, keyed as [`Edge::identity`] merges edges: by source, exact kind,
    /// target, physical occurrence and target release.
    Edge {
        /// The symbol the edge starts at.
        from: &'a SymbolFqdn,
        /// The provider's exact kind.
        kind: &'a crate::read::ExactKind,
        /// The symbol the edge points at.
        to: &'a SymbolFqdn,
        /// The physical occurrence, when the edge was read from source.
        occurrence: Option<&'a SourceUnitSpan>,
        /// The package or runtime release selected for the target.
        target_revision: Option<&'a crate::revision::Revision>,
    },
    /// One physical usage: its enclosing symbol, portable kind, target, source span and
    /// target release.
    Usage {
        /// The enclosing declaration, when established.
        enclosing: Option<&'a SymbolFqdn>,
        /// The portable kind the usage establishes.
        kind: EdgeKind,
        /// The symbol referenced at this location.
        target: &'a SymbolFqdn,
        /// The exact source unit and byte range.
        source: &'a SourceUnitSpan,
        /// The package or runtime release selected for the target.
        target_revision: Option<&'a crate::revision::Revision>,
    },
}

impl<'a> EdgeRecordIdentity<'a> {
    /// The identity of a merged edge record.
    #[must_use]
    pub fn edge(edge: &'a Edge) -> Self {
        Self::Edge {
            from: &edge.from,
            kind: &edge.kind,
            to: &edge.to,
            occurrence: edge.occurrence.as_ref(),
            target_revision: edge.target_revision.as_ref(),
        }
    }

    /// The identity of a physical usage record.
    #[must_use]
    pub fn usage(occurrence: &'a QueryOccurrence) -> Self {
        Self::Usage {
            enclosing: occurrence.enclosing.as_ref(),
            kind: occurrence.kind,
            target: &occurrence.target,
            source: &occurrence.source,
            target_revision: occurrence.target_revision.as_ref(),
        }
    }
}

impl EdgeRecordId {
    /// Derives the stable identity of one record in the publication named by
    /// `analyzer_revision` and `corpus_revision`, the revisions of its page.
    ///
    /// Every field is written to SHA-256 with its length or a presence tag first, so distinct
    /// identities never share an encoding; the first four digest bytes become the 8 hex
    /// characters. A usage that links an edge carries that edge's derived identity in `edge`.
    #[must_use]
    pub fn derive(
        record: EdgeRecordIdentity<'_>,
        analyzer_revision: &str,
        corpus_revision: &str,
    ) -> Self {
        use sha2::Digest as _;
        fn field(hasher: &mut sha2::Sha256, value: &str) {
            hasher.update((value.len() as u64).to_be_bytes());
            hasher.update(value.as_bytes());
        }
        fn optional(hasher: &mut sha2::Sha256, value: Option<&str>) {
            hasher.update([u8::from(value.is_some())]);
            if let Some(value) = value {
                field(hasher, value);
            }
        }
        fn release(hasher: &mut sha2::Sha256, value: Option<&crate::revision::Revision>) {
            optional(hasher, value.map(ToString::to_string).as_deref());
        }
        fn span(hasher: &mut sha2::Sha256, span: &SourceUnitSpan) {
            field(hasher, &span.unit.to_string());
            hasher.update(span.range.start.to_be_bytes());
            hasher.update(span.range.end.to_be_bytes());
        }
        let mut hasher = sha2::Sha256::new();
        field(&mut hasher, analyzer_revision);
        field(&mut hasher, corpus_revision);
        match record {
            EdgeRecordIdentity::Edge {
                from,
                kind,
                to,
                occurrence,
                target_revision,
            } => {
                field(&mut hasher, "edge");
                field(&mut hasher, from.as_str());
                field(&mut hasher, &kind.0);
                field(&mut hasher, to.as_str());
                hasher.update([u8::from(occurrence.is_some())]);
                if let Some(occurrence) = occurrence {
                    span(&mut hasher, occurrence);
                }
                release(&mut hasher, target_revision);
            }
            EdgeRecordIdentity::Usage {
                enclosing,
                kind,
                target,
                source,
                target_revision,
            } => {
                field(&mut hasher, "usage");
                optional(&mut hasher, enclosing.map(SymbolFqdn::as_str));
                field(&mut hasher, kind.as_ref());
                field(&mut hasher, target.as_str());
                span(&mut hasher, source);
                release(&mut hasher, target_revision);
            }
        }
        let digest = hasher.finalize();
        let mut id = String::with_capacity(EDGE_RECORD_ID_HEX_LEN);
        for byte in &digest[..EDGE_RECORD_ID_HEX_LEN / 2] {
            id.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
            id.push(char::from(b"0123456789abcdef"[usize::from(byte & 0x0f)]));
        }
        Self(id)
    }

    /// Accepts a shown identity.
    ///
    /// # Errors
    /// Returns `digest_invalid` for a value that is not exactly 8 lowercase hex characters.
    pub fn parse(value: &str) -> Result<Self, rift_error::RiftError> {
        if !edge_record_id_is_valid(value) {
            return rift_error::errors::core::digest_invalid().fail();
        }
        Ok(Self(value.to_owned()))
    }

    /// The shown identity.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn edge_record_id_is_valid(value: &str) -> bool {
    value.len() == EDGE_RECORD_ID_HEX_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// One edge merged by source, exact kind, target and physical occurrence.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeRecord {
    /// Stable identity derived from the edge and its publication.
    pub id: EdgeRecordId,
    /// Existing domain edge, including evidence and physical occurrence.
    pub edge: Edge,
}

/// One physical usage projected from an original selected-publication record.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeOccurrence {
    /// Stable identity derived from the usage and its publication. Projections of the same
    /// record share this value.
    pub id: EdgeRecordId,
    /// Identity of the related original edge, equal to that edge's `id`, only when the stored
    /// record establishes that link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge: Option<EdgeRecordId>,
    /// Physical usage. Equal locations do not establish equal original record identities.
    pub occurrence: QueryOccurrence,
}

/// One `in` or `out` adjacency selection, without ranking or path projection.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeSelection {
    /// One established subject or a list of distinct subjects whose complete adjacency is
    /// required. The answer holds one group per subject, in request order.
    pub fqdn: SymbolFqdns,
    /// Direction relative to each selected subject.
    pub direction: TraversalDirection,
    /// Portable edge kinds. Empty selects every available kind.
    #[schemars(extend("uniqueItems" = true))]
    pub kinds: Vec<EdgeKind>,
}

/// The optional projections of read records. An omitted member is `false`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(example = serde_json::json!({"source": true}))]
pub struct EdgeInclude {
    /// Attaches the sorted analyses that produced each merged edge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub providers: bool,
    /// Attaches source text to the selected records.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source: bool,
}

impl EdgeInclude {
    /// Whether the caller requested no projection.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.source && !self.providers
    }
}

/// One physical reference or call supplied by a selected provider.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueryOccurrence {
    /// The canonical symbol referenced at this location.
    pub target: SymbolFqdn,
    /// The enclosing declaration, when the provider can establish it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enclosing: Option<SymbolFqdn>,
    /// The exact source unit and UTF-8 byte range of the occurrence.
    pub source: SourceUnitSpan,
    /// The exact target contribution established by the resolver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_source: Option<SourceUnitSpan>,
    /// The package or runtime release selected for the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_revision: Option<crate::revision::Revision>,
    /// The edge established by this occurrence.
    pub kind: EdgeKind,
}

impl QueryOccurrence {
    /// The identity shared by projections of the same physical usage: enclosing symbol,
    /// kind, target, source span and target release.
    #[must_use]
    pub fn identity(&self) -> impl Ord + use<'_> {
        (
            self.enclosing.as_ref(),
            self.kind,
            &self.target,
            (
                &self.source.unit,
                self.source.range.start,
                self.source.range.end,
            ),
            self.target_revision.as_ref(),
        )
    }

    /// Whether the optional target coordinates fit this use's selected symbol.
    #[must_use]
    pub fn has_valid_target_evidence(&self) -> bool {
        crate::edge_projection::valid_target_evidence(
            &self.target,
            self.target_source.as_ref(),
            self.target_revision.as_ref(),
        )
    }
}

/// A symbol together with the contributions selected for this read.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuerySymbol {
    /// The logical symbol's current selected facts.
    pub symbol: Symbol,
    /// The selected contributions, each addressed by source unit, byte span, and revision.
    pub declarations: Vec<SymbolContribution>,
}

/// Selected source bytes, when their projection was requested.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuerySource {
    /// The physical source owner and path.
    pub unit: SourceAddress,
    /// Full digest of the selected physical bytes, including when text is unrequested.
    pub digest: crate::identity::SourceDigest,
    /// Exact UTF-8 text of the selected source unit, absent when unavailable or unrequested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// The raw edge request `/v1/edges` answers.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("anyOf" = [{"required": ["packages"]}, {"required": ["runtimes"]}, {"required": ["view"]}]))]
pub struct EdgeSearchRequest {
    /// Subjects, direction and kinds selected for this adjacency batch.
    pub edges: EdgeSelection,
    /// Exact eligible package domain. Required unless `view` retains that domain.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1, max = 20000))]
    pub packages: Vec<PackageIdentity>,
    /// Exact eligible runtime domain, retaining compiler or runtime versions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(min = 1, max = 20000))]
    pub runtimes: Vec<RuntimeIdentity>,
    /// Requested exact projections; source bytes use the same selected publication.
    #[serde(default, skip_serializing_if = "EdgeInclude::is_empty")]
    pub include: EdgeInclude,
    /// Original serving context. Continuation never selects latest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<CapturedViewId>,
}

/// Merged edge records for one requested subject on this page.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeGroup {
    /// Requested canonical subject, including when its adjacency is empty.
    pub seed: SymbolFqdn,
    /// Merged records, preserving distinct kinds and physical occurrences. Producer rows of the same edge consume one slot.
    pub edges: Vec<EdgeRecord>,
    /// Physical usages, including recursive and file-level locations without a caller symbol.
    /// Page limits count distinct merged edges and physical usages across their record identities.
    /// Multiple projections of one original record consume one slot; independent records
    /// consume separate slots even when their payloads or locations are equal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub occurrences: Vec<EdgeOccurrence>,
    /// Provider exhausted this subject's adjacency and established complete coverage.
    /// A page with `edge_coverage_missing` can carry retained witnesses with `complete: false`.
    pub complete: bool,
}

/// One raw edge page from an immutable selected publication.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeSearchPage {
    /// One authoritative group for every requested subject, in request order.
    #[schemars(length(min = 1))]
    pub groups: Vec<EdgeGroup>,
    /// Exact symbols reached by this page. Identical captured records may repeat across pages;
    /// conflicting records are refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub symbols: Vec<QuerySymbol>,
    /// Physical source catalog and requested bytes for reached declarations and occurrences.
    /// Identical captured records may repeat across pages; conflicting records are refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<QuerySource>,
    /// Existing warnings retained without treating missing facts as complete empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 32))]
    pub warnings: Vec<crate::read::ReadWarning>,
    /// Analyzer revision shared by every page and exact read.
    #[schemars(length(min = 1, max = 128))]
    pub analyzer_revision: String,
    /// Corpus revision shared by every page and exact read.
    #[schemars(length(min = 1, max = 128))]
    pub corpus_revision: String,
    /// Original serving context and expiry, including an empty adjacency.
    pub view: CapturedView,
}

/// A raw page or the existing typed unavailable outcome.
/// An unsupported operation uses the declared `503 application/problem+json` response
/// with the registered `rift.server.read_unsupported` value in `code`. Missing required
/// facts use the typed unavailable outcome, including `insufficient_coverage`.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged)]
pub enum EdgeSearchResult {
    /// Bounded records from the selected domain. Incomplete coverage is explicit in the
    /// affected groups and requires a coverage warning and at least one witnessed record.
    Page(EdgeSearchPage),
    /// Required edge facts cannot be established.
    Unavailable(crate::search_read::SearchUnavailable),
}

#[cfg(test)]
mod tests {
    use super::{EDGE_RECORD_ID_HEX_LEN, EdgeRecordId, EdgeRecordIdentity};
    use crate::identity::SymbolFqdn;
    use crate::read::{EdgeKind, ExactKind, SourceAddress, SourceUnitSpan, TextRange};
    use crate::revision::Revision;

    const FROM: &str = "rift://symbol/pypi/idna/~/python/idna/codec#Codec";
    const TO: &str = "rift://symbol/pypi/idna/~/python/idna/codec#Codec/decode";

    fn fqdn(value: &str) -> SymbolFqdn {
        serde_json::from_value(serde_json::json!(value)).expect("fqdn")
    }

    fn span(start: u64) -> SourceUnitSpan {
        SourceUnitSpan {
            unit: SourceAddress::parse(
                "rift://source?namespace=pypi&package=idna&path=idna/codec.py",
            )
            .expect("source address"),
            range: TextRange {
                start,
                end: start + 6,
            },
        }
    }

    const RELEASE: &str = "rift://revision/cargo/beacon@1.2.0";

    #[derive(Clone, Copy)]
    struct Case<'a> {
        from: &'a str,
        kind: &'a str,
        to: &'a str,
        at: Option<u64>,
        release: Option<&'a str>,
        analyzer: &'a str,
        corpus: &'a str,
    }

    const EDGE: Case<'static> = Case {
        from: FROM,
        kind: "contains",
        to: TO,
        at: None,
        release: None,
        analyzer: "8f3371e3",
        corpus: "9ed97ad7",
    };

    fn release(value: Option<&str>) -> Option<Revision> {
        value.map(|value| Revision::parse(value).expect("release"))
    }

    fn edge_id(case: Case<'_>) -> String {
        let (from, to, kind) = (
            fqdn(case.from),
            fqdn(case.to),
            ExactKind(case.kind.to_owned()),
        );
        let (occurrence, revision) = (case.at.map(span), release(case.release));
        let record = EdgeRecordIdentity::Edge {
            from: &from,
            kind: &kind,
            to: &to,
            occurrence: occurrence.as_ref(),
            target_revision: revision.as_ref(),
        };
        EdgeRecordId::derive(record, case.analyzer, case.corpus)
            .as_str()
            .to_owned()
    }

    fn usage_id(case: Case<'_>, kind: EdgeKind) -> String {
        let enclosing = (!case.from.is_empty()).then(|| fqdn(case.from));
        let (target, source) = (fqdn(case.to), span(case.at.unwrap_or(10)));
        let revision = release(case.release);
        let record = EdgeRecordIdentity::Usage {
            enclosing: enclosing.as_ref(),
            kind,
            target: &target,
            source: &source,
            target_revision: revision.as_ref(),
        };
        EdgeRecordId::derive(record, case.analyzer, case.corpus)
            .as_str()
            .to_owned()
    }

    #[test]
    fn derived_id_is_stable_eight_lowercase_hex_characters() {
        let first = edge_id(EDGE);
        assert_eq!(first, edge_id(EDGE));
        assert_eq!(first, "158b56c8");
        assert_eq!(usage_id(EDGE, EdgeKind::Calls), "cb81e3d9");
        let anonymous = Case { from: "", ..EDGE };
        for id in [first, usage_id(anonymous, EdgeKind::Calls)] {
            assert_eq!(id.len(), EDGE_RECORD_ID_HEX_LEN);
            let parsed = EdgeRecordId::parse(&id).expect("parse");
            let wire = serde_json::to_string(&parsed).expect("serialize");
            assert_eq!(
                serde_json::from_str::<EdgeRecordId>(&wire).expect("read"),
                parsed
            );
        }
    }

    #[test]
    fn every_identity_field_changes_the_id() {
        let base = Case {
            at: Some(10),
            release: Some(RELEASE),
            ..EDGE
        };
        let changed = [
            Case { from: TO, ..base },
            Case {
                kind: "call",
                ..base
            },
            Case { to: FROM, ..base },
            Case {
                at: Some(11),
                ..base
            },
            Case { at: None, ..base },
            Case {
                release: None,
                ..base
            },
            Case {
                release: Some("rift://revision/cargo/beacon@2.0.0"),
                ..base
            },
            Case {
                analyzer: "8f3371e4",
                ..base
            },
            Case {
                corpus: "9ed97ad8",
                ..base
            },
        ];
        for case in changed {
            assert_ne!(edge_id(case), edge_id(base));
        }
        let usage = usage_id(base, EdgeKind::Calls);
        for (case, kind) in [
            (Case { from: "", ..base }, EdgeKind::Calls),
            (Case { from: TO, ..base }, EdgeKind::Calls),
            (base, EdgeKind::References),
            (Case { to: FROM, ..base }, EdgeKind::Calls),
            (
                Case {
                    at: Some(11),
                    ..base
                },
                EdgeKind::Calls,
            ),
            (
                Case {
                    release: None,
                    ..base
                },
                EdgeKind::Calls,
            ),
            (
                Case {
                    release: Some("rift://revision/cargo/beacon@2.0.0"),
                    ..base
                },
                EdgeKind::Calls,
            ),
            (
                Case {
                    analyzer: "8f3371e4",
                    ..base
                },
                EdgeKind::Calls,
            ),
            (
                Case {
                    corpus: "9ed97ad8",
                    ..base
                },
                EdgeKind::Calls,
            ),
        ] {
            assert_ne!(usage_id(case, kind), usage);
        }
    }

    #[test]
    fn malformed_ids_are_refused() {
        for value in [
            "63d8dd9",
            "63d8dd9d4",
            "63D8DD9D",
            "63d8dd9g",
            &"a".repeat(64),
        ] {
            assert!(EdgeRecordId::parse(value).is_err(), "{value}");
            let wire = serde_json::to_string(value).expect("serialize");
            assert!(
                serde_json::from_str::<EdgeRecordId>(&wire).is_err(),
                "{value}"
            );
        }
    }
}
