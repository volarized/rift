//! Provider and source catalog contracts.

mod adapter;
mod assembly;
mod fact;
mod occurrence;
pub mod traversal;
pub use occurrence::{
    CandidateOccurrences, OCCURRENCE_PUBLICATION_BYTES_MAX, OCCURRENCE_TARGETS_MAX,
    OccurrencePublication, OccurrenceRead, OccurrenceSelection, PortableOccurrence,
};

pub use adapter::{
    AdapterError, AdapterPublication, AdapterViolation, ProviderInputMode, PublicationCoverage,
};
pub use assembly::{
    AssembledSymbol, AssemblySources, CandidateContribution, PresentationDisagreement,
    PresentationField, SymbolAssembler, SymbolCandidateCatalog, SymbolCandidateIdentity,
};
pub use fact::{DirectFactAdapter, DirectFactError, DirectFactInput, DirectFactViolation};

mod composition;
mod normalization;
mod publication;

pub use composition::{
    CacheUpdate, Component, CompositionBuilder, CompositionEditor, CompositionScope, Flow,
    FlowCardinality, JoinCoverage, JoinItem, JoinSides, KeyJoinPolicy, KeyedFlow, MissingSide,
    PerKeyCache, ProviderComposition, StageDescriptor, StagePath, join_keyed,
};
pub use normalization::{
    AssociationCandidate, AssociationState, NormalizedEdge, NormalizedGraph, NormalizedReference,
    NormalizedSyntaxUnit, NormalizedTarget, Normalizer, Scope, SyntaxUnitReceipt,
    VerifiedSyntaxUnit,
};
pub use publication::{
    CONTRIBUTIONS_PER_PROVIDER_MAX_DEFAULT, CONTRIBUTIONS_TOTAL_MAX_DEFAULT, PROVIDERS_MAX_DEFAULT,
    ProviderPublication, PublicationLimits, PublicationSet, PublicationStore, SourceBindings,
    SourceBlock,
};

/// Compile-time marker for provider-layer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderLayer;
