//! Provider and source catalog contracts.

mod adapter;
mod assembly;
mod fact;
mod occurrence;
pub mod traversal;
pub use occurrence::{
    CandidateOccurrences, OccurrencePublication, OccurrenceRead, OccurrenceSelection,
    PortableOccurrence, release_candidate,
};

pub use adapter::{
    AdapterError, AdapterPublication, AdapterViolation, ProviderInputMode, PublicationCoverage,
};
pub use assembly::{
    AssembledSymbol, AssemblySources, CandidateContribution, PresentationDisagreement,
    PresentationField, RankedMember, RustDeclarationOrder, SymbolAssembler, SymbolCandidateCatalog,
    SymbolCandidateIdentity,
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
    AssociationCandidate, AssociationState, FileRuns, NormalizedEdge, NormalizedGraph,
    NormalizedReference, NormalizedSyntaxUnit, NormalizedTarget, Normalizer, RowLayer, Scope,
    SyntaxUnitKey, SyntaxUnitReceipt, VerifiedSyntaxUnit,
};
pub use publication::{ProviderPublication, PublicationSet, SourceBindings, SourceBlock};

/// Compile-time marker for provider-layer ownership.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderLayer;
