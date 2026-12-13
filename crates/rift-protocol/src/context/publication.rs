use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::SourceDigest;

use super::{CONTEXT_SELECTIONS_MAX, ContextOwner, SelectedRelease, SelectionUnavailable};

pub(super) const CONTEXT_BYTES_MAX: usize = 16 * 1024 * 1024;

/// Analyzer and covering corpus revision reported by a publication read, including a miss.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "EvidenceInput")]
pub struct PublicationEvidence {
    analyzer_revision: String,
    corpus_revision: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EvidenceInput {
    /// Analyzer revision supplied by the operation that read the publication.
    #[schemars(length(min = 1, max = crate::revision::REVISION_BYTES_MAX))]
    analyzer_revision: String,
    /// Corpus revision covering the selected releases, artifacts and resolver inputs.
    #[schemars(length(min = 1, max = crate::revision::REVISION_BYTES_MAX))]
    corpus_revision: String,
}

impl JsonSchema for PublicationEvidence {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "PublicationEvidence".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        EvidenceInput::json_schema(generator)
    }
}

impl TryFrom<EvidenceInput> for PublicationEvidence {
    type Error = &'static str;
    fn try_from(input: EvidenceInput) -> Result<Self, Self::Error> {
        Self::new(&input.analyzer_revision, &input.corpus_revision).map_err(
            |_| "publication evidence requires bounded, nonempty analyzer and corpus revisions",
        )
    }
}

impl PublicationEvidence {
    /// Accepts the revisions supplied by the operation that read the publication.
    ///
    /// The corpus revision covers the selected release, artifact and resolver inputs. Reading
    /// a capability or inventory again after an operation does not establish this evidence.
    ///
    /// # Errors
    /// Refuses empty, excessive or control-character revision labels.
    pub fn new(
        analyzer_revision: &str,
        corpus_revision: &str,
    ) -> Result<Self, SelectionUnavailable> {
        let valid = [analyzer_revision, corpus_revision].iter().all(|value| {
            !value.is_empty()
                && value.len() <= crate::revision::REVISION_BYTES_MAX
                && !value.chars().any(char::is_control)
        });
        if !valid {
            return Err(SelectionUnavailable::EvidenceAbsent);
        }
        Ok(Self {
            analyzer_revision: analyzer_revision.to_owned(),
            corpus_revision: corpus_revision.to_owned(),
        })
    }

    /// Analyzer revision supplied by the selected publication.
    #[must_use]
    pub fn analyzer_revision(&self) -> &str {
        &self.analyzer_revision
    }

    /// Corpus revision covering the selected releases and resolver inputs.
    #[must_use]
    pub fn corpus_revision(&self) -> &str {
        &self.corpus_revision
    }

    /// Requires agreement with another operation's publication, including empty results.
    ///
    /// # Errors
    /// Refuses a changed analyzer or corpus revision.
    pub fn accept(&self, other: &Self) -> Result<(), SelectionUnavailable> {
        if self != other {
            return Err(SelectionUnavailable::Stale);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct SelectionKey {
    owner: ContextOwner,
    revision: String,
    artifact: Option<String>,
}

#[derive(Debug)]
struct SelectedPublication {
    artifact_digest: Option<SourceDigest>,
    inputs: super::ResolverInputs,
    evidence: PublicationEvidence,
}

/// Publication evidence retained for every release and artifact selected by one read.
#[derive(Debug, Default)]
pub struct ReadPublications {
    selections: BTreeMap<SelectionKey, SelectedPublication>,
    bytes: usize,
}

impl ReadPublications {
    /// Records an operation's publication before using its answer or absence claim.
    ///
    /// Each importer can select a different release of the same owner. Repeated reads of one
    /// release and artifact require equal resolver inputs and covering publication evidence.
    ///
    /// # Errors
    /// Refuses changed inputs or publications, and excessive retained state.
    pub fn admit(
        &mut self,
        selected: &SelectedRelease,
        evidence: &PublicationEvidence,
    ) -> Result<(), SelectionUnavailable> {
        let artifact = selected
            .artifact()
            .map(|artifact| artifact.filename().0.clone());
        let digest = selected
            .artifact()
            .map(|artifact| artifact.content_digest().clone());
        let key = SelectionKey {
            owner: selected.owner().clone(),
            revision: selected.revision().to_owned(),
            artifact,
        };
        if let Some(held) = self.selections.get(&key) {
            if held.artifact_digest != digest || &held.inputs != selected.inputs() {
                return Err(SelectionUnavailable::Stale);
            }
            return held.evidence.accept(evidence);
        }
        let bytes = serde_json::to_vec(&(
            selected.owner(),
            selected.revision(),
            selected.artifact(),
            evidence,
        ))
        .map_err(|_| SelectionUnavailable::Bound)?
        .len()
        .saturating_add(selected.inputs().bytes());
        let total = self.bytes.saturating_add(bytes);
        if self.selections.len() >= CONTEXT_SELECTIONS_MAX || total > CONTEXT_BYTES_MAX {
            return Err(SelectionUnavailable::Bound);
        }
        self.selections.insert(
            key,
            SelectedPublication {
                artifact_digest: digest,
                inputs: selected.inputs().clone(),
                evidence: evidence.clone(),
            },
        );
        self.bytes = total;
        Ok(())
    }
}

/// One operation's value and the publication evidence returned with that value.
#[derive(Clone, Debug, PartialEq)]
pub struct PublicationRead<T> {
    /// Value returned by the operation, including missing or unavailable outcomes.
    pub value: T,
    /// Covering evidence supplied by that operation.
    pub evidence: PublicationEvidence,
}

/// Agreement across operations covered by one corpus revision.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(
    tag = "state",
    content = "evidence",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum PublicationAgreement {
    /// No operation has been observed.
    #[default]
    Unread,
    /// The first operation's evidence.
    Read(PublicationEvidence),
}

impl PublicationAgreement {
    /// Checks the next operation before using its answer, including a miss.
    ///
    /// # Errors
    /// Refuses a changed covering publication.
    pub fn observe(&mut self, evidence: &PublicationEvidence) -> Result<(), SelectionUnavailable> {
        match self {
            Self::Unread => {
                *self = Self::Read(evidence.clone());
                Ok(())
            }
            Self::Read(held) => held.accept(evidence),
        }
    }

    /// Checks the evidence another agreement holds, when it read any operation.
    ///
    /// # Errors
    /// Refuses a changed covering publication.
    pub fn join(&mut self, other: &Self) -> Result<(), SelectionUnavailable> {
        other
            .evidence()
            .map_or(Ok(()), |evidence| self.observe(evidence))
    }

    /// Covering evidence supplied by the first observed operation.
    #[must_use]
    pub const fn evidence(&self) -> Option<&PublicationEvidence> {
        match self {
            Self::Unread => None,
            Self::Read(evidence) => Some(evidence),
        }
    }
}
