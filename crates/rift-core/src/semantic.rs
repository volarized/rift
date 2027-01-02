//! Provider Contributions and normalized symbol records.

mod retained_extensions;
mod retained_size;

use std::collections::BTreeSet;
use std::sync::Arc;

use rift_error::{RiftError, errors};
pub use rift_protocol::read::{
    Documentation, DocumentationFormat, ExactKind, ExtensionKey, ExtensionValue, Extensions,
    Language, PackageIdentity, Signature, SourceKind, SourceLocation, SymbolKind, TypeBinding,
};

use crate::{
    IndexRevision, ProviderId, ProviderRevision, ProviderSymbolId, SourceRevision, SourceUnitId,
    TreeRevision, is_canonical_ascii_name,
};
use rift_protocol::identity::SymbolAddress;

/// Maximum portable facts of one kind carried by one Contribution.
pub const CONTRIBUTION_FACTS_MAX: usize = 256;
/// Maximum equivalence evidence entries carried by one Contribution.
pub const CONTRIBUTION_EVIDENCE_MAX: usize = 64;
/// Maximum namespaced facts carried by one Contribution.
pub const CONTRIBUTION_NAMESPACES_MAX: usize = 64;
/// Maximum encoded bytes in one namespaced fact.
pub const CONTRIBUTION_NAMESPACE_BYTES_MAX: usize = 65_536;

/// Source revisions to which one Contribution applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceApplicability {
    /// Fact applies to one captured source catalog and tree.
    Exact {
        /// Source catalog revision the provider read.
        source_revision: SourceRevision,
        /// Project tree revision the provider read.
        tree_revision: TreeRevision,
    },
    /// Fact does not depend on source bytes.
    Independent,
}

impl SourceApplicability {
    /// Returns whether this applicability participates in captured revisions.
    #[must_use]
    pub const fn applies_to(
        self,
        source_revision: SourceRevision,
        tree_revision: TreeRevision,
    ) -> bool {
        match self {
            Self::Exact {
                source_revision: expected_source,
                tree_revision: expected_tree,
            } => {
                expected_source.get() == source_revision.get()
                    && expected_tree.get() == tree_revision.get()
            }
            Self::Independent => true,
        }
    }
}

/// Provider-local reference to one Contribution across publications.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContributionReference {
    provider: ProviderId,
    symbol: ProviderSymbolId,
}

impl ContributionReference {
    /// Constructs one provider-local Contribution reference.
    #[must_use]
    pub const fn new(provider: ProviderId, symbol: ProviderSymbolId) -> Self {
        Self { provider, symbol }
    }

    /// Returns provider identity.
    #[must_use]
    pub const fn provider(&self) -> &ProviderId {
        &self.provider
    }

    /// Returns the provider-local symbol identity.
    #[must_use]
    pub const fn symbol(&self) -> &ProviderSymbolId {
        &self.symbol
    }
}

/// Identity of one immutable Contribution.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContributionKey {
    reference: ContributionReference,
    publication: ProviderRevision,
}

impl ContributionKey {
    /// Constructs one Contribution key.
    #[must_use]
    pub const fn new(
        provider: ProviderId,
        publication: ProviderRevision,
        symbol: ProviderSymbolId,
    ) -> Self {
        Self {
            reference: ContributionReference::new(provider, symbol),
            publication,
        }
    }

    /// Returns provider-local reference.
    #[must_use]
    pub const fn reference(&self) -> &ContributionReference {
        &self.reference
    }

    /// Returns provider publication revision.
    #[must_use]
    pub const fn publication(&self) -> ProviderRevision {
        self.publication
    }
}

/// Half-open byte range in one source unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceRange {
    start: u64,
    end: u64,
}

impl SourceRange {
    /// Returns the source range of an empty source unit.
    #[must_use]
    pub const fn empty() -> Self {
        Self { start: 0, end: 0 }
    }

    /// Constructs a non-empty half-open range.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when end does not follow start.
    pub fn new(start: u64, end: u64) -> Result<Self, RiftError> {
        if start >= end {
            return errors::core::contribution_invalid_source_range()
                .field("source.range")
                .fail();
        }
        Ok(Self { start, end })
    }

    /// Restores a range from its stored bounds: 0-0 is the range of an empty source unit, and
    /// any other range is non-empty.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an empty range past the first byte and for a reversed one.
    pub fn restore(start: u64, end: u64) -> Result<Self, RiftError> {
        if start == 0 && end == 0 {
            return Ok(Self::empty());
        }
        Self::new(start, end)
    }

    /// Returns first byte.
    #[must_use]
    pub const fn start(self) -> u64 {
        self.start
    }

    /// Returns one past last byte.
    #[must_use]
    pub const fn end(self) -> u64 {
        self.end
    }
}

/// Exact declaration coordinates supplied by one provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclarationBinding {
    unit: SourceUnitId,
    range: SourceRange,
}

impl DeclarationBinding {
    /// Constructs one source declaration binding.
    #[must_use]
    pub const fn new(unit: SourceUnitId, range: SourceRange) -> Self {
        Self { unit, range }
    }

    /// Returns source unit.
    #[must_use]
    pub const fn unit(&self) -> &SourceUnitId {
        &self.unit
    }

    /// Returns declaration byte range.
    #[must_use]
    pub const fn range(&self) -> SourceRange {
        self.range
    }
}

impl From<&DeclarationBinding> for rift_protocol::read::SourceUnitSpan {
    fn from(binding: &DeclarationBinding) -> Self {
        Self {
            unit: binding.unit().address(),
            range: rift_protocol::read::TextRange {
                start: binding.range().start(),
                end: binding.range().end(),
            },
        }
    }
}

/// Where one provider fact came from.
#[derive(Debug, Clone, PartialEq)]
pub struct ContributionOrigin {
    location: ContributionLocation,
    source_kind: SourceKind,
}

#[derive(Debug, Clone, PartialEq)]
enum ContributionLocation {
    Missing,
    Project,
    Other(Box<SourceLocation>),
}

static UNOWNED_PROJECT: SourceLocation = SourceLocation::Project { package: None };

impl ContributionOrigin {
    /// Constructs authored or generated origin.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when synthetic source has a location or other source does not.
    pub fn new(
        location: Option<SourceLocation>,
        source_kind: SourceKind,
    ) -> Result<Self, RiftError> {
        let synthetic = source_kind == SourceKind::Synthetic;
        if synthetic == location.is_some() {
            return errors::core::contribution_invalid_origin()
                .field("origin")
                .fail();
        }
        let location = match location {
            None => ContributionLocation::Missing,
            Some(SourceLocation::Project { package: None }) => ContributionLocation::Project,
            Some(location) => ContributionLocation::Other(Box::new(location)),
        };
        Ok(Self {
            location,
            source_kind,
        })
    }

    /// Returns source location.
    #[must_use]
    pub const fn location(&self) -> Option<&SourceLocation> {
        match &self.location {
            ContributionLocation::Missing => None,
            ContributionLocation::Project => Some(&UNOWNED_PROJECT),
            ContributionLocation::Other(location) => Some(location),
        }
    }

    /// Returns source kind.
    #[must_use]
    pub const fn source_kind(&self) -> SourceKind {
        self.source_kind
    }
}

/// Portable facts one provider supplies for one symbol.
#[derive(Debug, Clone, PartialEq)]
pub struct PortableSymbolFacts {
    class: Arc<SymbolClass>,
    container: Option<ContributionReference>,
    material: Arc<PortableMaterial>,
    text: Option<Arc<DeclarationText>>,
    document_local: bool,
}

/// Most declarations have neither a signature nor a comment. Keep the two
/// shared slices together only for declarations that supply either one.
#[derive(Debug, Clone, Default, PartialEq)]
struct DeclarationText {
    signatures: Arc<[Signature]>,
    documentation: Arc<[Documentation]>,
}

/// Portable values retained unchanged when an admitted declaration enters a new revision.
#[derive(Debug, Clone, PartialEq)]
struct PortableMaterial {
    name: Box<str>,
    // A top-level declaration often spells the same name twice.
    qualified_name: Option<Box<str>>,
    visibility: Option<Box<str>>,
}

/// Declarations of the same kind often have all these facts in common.
#[derive(Debug, Clone, PartialEq)]
struct SymbolClass {
    language: Language,
    kind: ExactKind,
    kinds: Vec<SymbolKind>,
    modifiers: Vec<String>,
    types: Vec<TypeBinding>,
}

impl PortableSymbolFacts {
    /// Constructs required portable symbol facts.
    #[must_use]
    pub fn new(
        language: Language,
        name: impl Into<String>,
        qualified_name: impl Into<String>,
        kind: ExactKind,
    ) -> Self {
        let name = name.into();
        let qualified_name = qualified_name.into();
        Self {
            class: Arc::new(SymbolClass {
                language,
                kind,
                kinds: Vec::new(),
                modifiers: Vec::new(),
                types: Vec::new(),
            }),
            container: None,
            material: Arc::new(PortableMaterial {
                qualified_name: (qualified_name != name).then(|| qualified_name.into_boxed_str()),
                name: name.into_boxed_str(),
                visibility: None,
            }),
            text: None,
            document_local: false,
        }
    }

    /// Reuses the language, kind and type facts of another declaration when
    /// they all agree. A later change to either declaration keeps the other intact.
    pub fn share_class_with(&mut self, other: &Self) {
        if self.class == other.class {
            self.class = Arc::clone(&other.class);
        }
    }

    /// Sets portable kinds.
    #[must_use]
    pub fn kinds(mut self, kinds: Vec<SymbolKind>) -> Self {
        Arc::make_mut(&mut self.class).kinds = kinds;
        self
    }

    /// Sets containing symbol reference.
    #[must_use]
    pub fn container(mut self, container: ContributionReference) -> Self {
        self.container = Some(container);
        self
    }

    /// Sets language modifiers.
    #[must_use]
    pub fn modifiers(mut self, modifiers: Vec<String>) -> Self {
        Arc::make_mut(&mut self.class).modifiers = modifiers;
        self
    }

    /// Sets authored visibility spelling.
    #[must_use]
    pub fn visibility(mut self, visibility: impl Into<String>) -> Self {
        Arc::make_mut(&mut self.material).visibility = Some(visibility.into().into_boxed_str());
        self
    }

    /// Sets callable signatures.
    #[must_use]
    pub fn signatures(self, signatures: Vec<Signature>) -> Self {
        self.with_shared_signatures(signatures.into())
    }

    /// Sets shared callable signatures.
    #[must_use]
    pub fn with_shared_signatures(mut self, signatures: Arc<[Signature]>) -> Self {
        if signatures.is_empty() && self.documentation_blocks().is_empty() {
            self.text = None;
        } else {
            Arc::make_mut(self.text.get_or_insert_default()).signatures = signatures;
        }
        self
    }

    /// Sets type facts.
    #[must_use]
    pub fn types(mut self, types: Vec<TypeBinding>) -> Self {
        Arc::make_mut(&mut self.class).types = types;
        self
    }

    /// Sets documentation blocks.
    #[must_use]
    pub fn documentation(self, documentation: Vec<Documentation>) -> Self {
        self.with_shared_documentation(documentation.into())
    }

    /// Sets shared documentation blocks.
    #[must_use]
    pub fn with_shared_documentation(mut self, documentation: Arc<[Documentation]>) -> Self {
        if documentation.is_empty() && self.signatures_slice().is_empty() {
            self.text = None;
        } else {
            Arc::make_mut(self.text.get_or_insert_default()).documentation = documentation;
        }
        self
    }

    /// Sets document-local classification.
    #[must_use]
    pub const fn document_local(mut self, document_local: bool) -> Self {
        self.document_local = document_local;
        self
    }

    /// Returns language.
    #[must_use]
    pub fn language(&self) -> &Language {
        &self.class.language
    }

    /// Returns short name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.material.name
    }

    /// Returns provider-qualified name.
    #[must_use]
    pub fn qualified_name(&self) -> &str {
        self.material
            .qualified_name
            .as_deref()
            .unwrap_or(&self.material.name)
    }

    /// Returns exact provider kind.
    #[must_use]
    pub fn kind(&self) -> &ExactKind {
        &self.class.kind
    }

    /// Returns portable kinds.
    #[must_use]
    pub fn symbol_kinds(&self) -> &[SymbolKind] {
        &self.class.kinds
    }

    /// Returns containing symbol reference.
    #[must_use]
    pub const fn container_reference(&self) -> Option<&ContributionReference> {
        self.container.as_ref()
    }

    /// Returns language modifiers.
    #[must_use]
    pub fn modifier_words(&self) -> &[String] {
        &self.class.modifiers
    }

    /// Returns authored visibility spelling.
    #[must_use]
    pub fn visibility_spelling(&self) -> Option<&str> {
        self.material.visibility.as_deref()
    }

    /// Returns type facts.
    #[must_use]
    pub fn type_bindings(&self) -> &[TypeBinding] {
        &self.class.types
    }

    /// Returns callable signatures.
    #[must_use]
    pub fn signatures_slice(&self) -> &[Signature] {
        self.text.as_ref().map_or(&[], |text| &text.signatures)
    }

    /// Returns documentation blocks.
    #[must_use]
    pub fn documentation_blocks(&self) -> &[Documentation] {
        self.text.as_ref().map_or(&[], |text| &text.documentation)
    }

    /// Returns document-local classification.
    #[must_use]
    pub const fn is_document_local(&self) -> bool {
        self.document_local
    }
}

/// Evidence a provider supplies for Contribution association.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EquivalenceEvidence {
    /// Exact declaration binding shared with another Contribution.
    Declaration(DeclarationBinding),
    /// Registered provider rule states target describes same declaration.
    Explicit(ContributionReference),
    /// Provider offers target only as a candidate.
    Candidate(ContributionReference),
}

/// Portable role of one semantic reference.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, strum::VariantArray, serde::Serialize, serde::Deserialize,
)]
pub enum ReferenceRole {
    /// Reference declares its target.
    Definition,
    /// Reference reads its target.
    Read,
    /// Reference writes its target.
    Write,
    /// Reference imports its target.
    Import,
    /// Reference calls its target.
    Call,
    /// Reference names a type.
    Type,
    /// Provider does not expose a portable role.
    Unknown,
}

/// One source occurrence and its candidate targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticReference {
    source: DeclarationBinding,
    role: ReferenceRole,
    targets: Vec<ContributionReference>,
}

impl SemanticReference {
    /// Creates one validated reference.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when targets are empty, duplicated, or oversized.
    pub fn new(
        source: DeclarationBinding,
        role: ReferenceRole,
        targets: Vec<ContributionReference>,
    ) -> Result<Self, RiftError> {
        let unique: BTreeSet<_> = targets.iter().collect();
        if targets.is_empty()
            || targets.len() > CONTRIBUTION_FACTS_MAX
            || unique.len() != targets.len()
        {
            return errors::core::contribution_invalid_reference()
                .field("references.targets")
                .fail();
        }
        Ok(Self {
            source,
            role,
            targets,
        })
    }

    /// Returns source occurrence.
    #[must_use]
    pub const fn source(&self) -> &DeclarationBinding {
        &self.source
    }

    /// Returns portable role.
    #[must_use]
    pub const fn role(&self) -> ReferenceRole {
        self.role
    }

    /// Returns candidate targets.
    #[must_use]
    pub fn targets(&self) -> &[ContributionReference] {
        &self.targets
    }
}

/// Portable edge kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    /// Source references target.
    Reference,
    /// Source defines target.
    Definition,
    /// Source implements target.
    Implementation,
    /// Source is a type definition for target.
    TypeDefinition,
    /// Source is another name for target.
    Alias,
}

/// One edge declared by a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributionEdge {
    kind: EdgeKind,
    target: ContributionReference,
    derivation: Option<rift_protocol::read::EdgeDerivation>,
    occurrence: Option<DeclarationBinding>,
    target_source: Option<Box<DeclarationBinding>>,
}

impl ContributionEdge {
    /// Creates one edge.
    #[must_use]
    pub const fn new(kind: EdgeKind, target: ContributionReference) -> Self {
        Self {
            kind,
            target,
            derivation: None,
            occurrence: None,
            target_source: None,
        }
    }

    /// Retains the provider's supplied derivation without inferring it from the kind.
    #[must_use]
    pub const fn with_derivation(
        mut self,
        derivation: rift_protocol::read::EdgeDerivation,
    ) -> Self {
        self.derivation = Some(derivation);
        self
    }

    /// Retains the exact source occurrence, including an optional supplied syntax element.
    #[must_use]
    pub fn with_occurrence(mut self, occurrence: DeclarationBinding) -> Self {
        self.occurrence = Some(occurrence);
        self
    }

    /// Carries the exact target declaration the provider selected, when present.
    #[must_use]
    pub fn with_target_source(mut self, target: Option<DeclarationBinding>) -> Self {
        self.target_source = target.map(Box::new);
        self
    }

    /// The target binding established by the edge's provider.
    #[must_use]
    pub fn target_source(&self) -> Option<&DeclarationBinding> {
        self.target_source.as_deref()
    }

    /// The supplied derivation. Absent means the provider did not establish it.
    #[must_use]
    pub const fn derivation(&self) -> Option<rift_protocol::read::EdgeDerivation> {
        self.derivation
    }

    /// The supplied physical occurrence. Source-less edges have no occurrence.
    #[must_use]
    pub const fn occurrence(&self) -> Option<&DeclarationBinding> {
        self.occurrence.as_ref()
    }

    /// Returns portable edge kind.
    #[must_use]
    pub const fn kind(&self) -> EdgeKind {
        self.kind
    }

    /// Returns target Contribution.
    #[must_use]
    pub const fn target(&self) -> &ContributionReference {
        &self.target
    }
}

/// One immutable provider record.
#[derive(Debug, Clone, PartialEq)]
pub struct Contribution {
    key: ContributionKey,
    applicability: SourceApplicability,
    material: Arc<ContributionMaterial>,
}

/// Evidence admitted together and retained unchanged across exact source revisions.
#[derive(Debug)]
struct ContributionMaterial {
    facts: Option<PortableSymbolFacts>,
    origin: ContributionOrigin,
    source: Option<DeclarationBinding>,
    identity_anchor: Option<SymbolAddress>,
    candidate_binding: Option<Arc<rift_protocol::symbol_read::SymbolBinding>>,
    additional: Option<Box<AdditionalFacts>>,
}

// A syntax declaration normally carries none of these. Keep their buffers
// together only for providers that supply them.
#[derive(Debug, Default)]
struct AdditionalFacts {
    equivalence: Vec<EquivalenceEvidence>,
    references: Vec<SemanticReference>,
    edges: Vec<ContributionEdge>,
    namespaced: Extensions,
    namespaced_material_bytes: usize,
}

impl ContributionMaterial {
    fn additional(&self) -> &AdditionalFacts {
        static EMPTY: std::sync::LazyLock<AdditionalFacts> =
            std::sync::LazyLock::new(AdditionalFacts::default);
        self.additional.as_deref().unwrap_or(&EMPTY)
    }
}

impl PartialEq for ContributionMaterial {
    fn eq(&self, other: &Self) -> bool {
        self.facts == other.facts
            && self.origin == other.origin
            && self.source == other.source
            && self.identity_anchor == other.identity_anchor
            && self.candidate_binding == other.candidate_binding
            && self.additional().equivalence == other.additional().equivalence
            && self.additional().references == other.additional().references
            && self.additional().edges == other.additional().edges
            && self.additional().namespaced == other.additional().namespaced
    }
}

impl Contribution {
    /// Material retained by validated provider-specific facts, including clones.
    #[must_use]
    pub fn namespaced_material_bytes(&self) -> usize {
        self.material.additional().namespaced_material_bytes
    }

    /// Starts one Contribution builder with portable facts.
    #[must_use]
    pub fn builder(
        key: ContributionKey,
        applicability: SourceApplicability,
        facts: PortableSymbolFacts,
        origin: ContributionOrigin,
    ) -> ContributionBuilder {
        ContributionBuilder::new(key, applicability, Some(facts), origin)
    }

    /// Starts one Contribution builder without portable facts.
    #[must_use]
    pub fn fact_builder(
        key: ContributionKey,
        applicability: SourceApplicability,
        origin: ContributionOrigin,
    ) -> ContributionBuilder {
        ContributionBuilder::new(key, applicability, None, origin)
    }

    /// Carries a previously admitted exact contribution into a new captured revision.
    ///
    /// The provider must establish that the source and its placement have stayed equal.
    /// Independent or differently scoped source evidence cannot enter this path.
    #[must_use]
    pub fn at_exact_revision(
        &self,
        held: (SourceRevision, TreeRevision),
        current: (ProviderRevision, SourceRevision, TreeRevision),
    ) -> Option<Self> {
        if self.applicability
            != (SourceApplicability::Exact {
                source_revision: held.0,
                tree_revision: held.1,
            })
        {
            return None;
        }
        let mut current_row = self.clone();
        current_row.key.publication = current.0;
        current_row.applicability = SourceApplicability::Exact {
            source_revision: current.1,
            tree_revision: current.2,
        };
        Some(current_row)
    }

    /// Returns immutable Contribution key.
    #[must_use]
    pub const fn key(&self) -> &ContributionKey {
        &self.key
    }

    /// Returns source applicability.
    #[must_use]
    pub const fn applicability(&self) -> SourceApplicability {
        self.applicability
    }

    /// Returns portable facts when supplied.
    #[must_use]
    pub fn facts(&self) -> Option<&PortableSymbolFacts> {
        self.material.facts.as_ref()
    }

    /// Returns fact origin.
    #[must_use]
    pub fn origin(&self) -> &ContributionOrigin {
        &self.material.origin
    }

    /// Returns declaration binding.
    #[must_use]
    pub fn source(&self) -> Option<&DeclarationBinding> {
        self.material.source.as_ref()
    }

    /// Returns established identity anchor.
    #[must_use]
    pub fn identity_anchor(&self) -> Option<&SymbolAddress> {
        self.material.identity_anchor.as_ref()
    }

    /// Complete resolver facts distinguishing contributions that can share source bytes.
    #[must_use]
    pub fn candidate_binding(&self) -> Option<&rift_protocol::symbol_read::SymbolBinding> {
        self.material.candidate_binding.as_deref()
    }

    /// Returns association evidence.
    #[must_use]
    pub fn equivalence(&self) -> &[EquivalenceEvidence] {
        &self.material.additional().equivalence
    }

    /// Returns semantic references.
    #[must_use]
    pub fn references(&self) -> &[SemanticReference] {
        &self.material.additional().references
    }

    /// Returns declared edges.
    #[must_use]
    pub fn edges(&self) -> &[ContributionEdge] {
        &self.material.additional().edges
    }

    /// Returns provider-specific facts.
    #[must_use]
    pub fn namespaced(&self) -> &Extensions {
        &self.material.additional().namespaced
    }
}

/// Builder for one validated immutable Contribution.
#[derive(Debug)]
pub struct ContributionBuilder {
    key: ContributionKey,
    applicability: SourceApplicability,
    material: ContributionMaterial,
}

impl ContributionBuilder {
    fn new(
        key: ContributionKey,
        applicability: SourceApplicability,
        facts: Option<PortableSymbolFacts>,
        origin: ContributionOrigin,
    ) -> Self {
        Self {
            key,
            applicability,
            material: ContributionMaterial {
                facts,
                origin,
                source: None,
                identity_anchor: None,
                candidate_binding: None,
                additional: None,
            },
        }
    }

    /// Sets exact declaration binding.
    #[must_use]
    pub fn source(mut self, source: DeclarationBinding) -> Self {
        self.material.source = Some(source);
        self
    }

    /// Sets a semantic identity anchor, with or without a source declaration.
    #[must_use]
    pub fn identity_anchor(mut self, identity: SymbolAddress) -> Self {
        self.material.identity_anchor = Some(identity);
        self
    }

    /// Sets the complete resolver binding established by this provider.
    #[must_use]
    pub fn candidate_binding(mut self, binding: rift_protocol::symbol_read::SymbolBinding) -> Self {
        self.material.candidate_binding = (!binding.is_empty()).then(|| Arc::new(binding));
        self
    }

    /// Sets association evidence.
    #[must_use]
    pub fn equivalence(mut self, evidence: Vec<EquivalenceEvidence>) -> Self {
        self.material.additional.get_or_insert_default().equivalence = evidence;
        self
    }

    /// Sets semantic references.
    #[must_use]
    pub fn references(mut self, references: Vec<SemanticReference>) -> Self {
        self.material.additional.get_or_insert_default().references = references;
        self
    }

    /// Sets declared edges.
    #[must_use]
    pub fn edges(mut self, edges: Vec<ContributionEdge>) -> Self {
        self.material.additional.get_or_insert_default().edges = edges;
        self
    }

    /// Sets provider-specific facts.
    #[must_use]
    pub fn namespaced(mut self, namespaced: Extensions) -> Self {
        self.material.additional.get_or_insert_default().namespaced = namespaced;
        self
    }

    /// Validates and builds Contribution.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for invalid facts, bounds, origin, or identity evidence.
    pub fn build(mut self) -> Result<Contribution, RiftError> {
        validate_contribution(&self.material)?;
        if let Some(additional) = &mut self.material.additional {
            additional.namespaced_material_bytes =
                retained_extensions::compact(&mut additional.namespaced);
        }
        Ok(Contribution {
            key: self.key,
            applicability: self.applicability,
            material: Arc::new(self.material),
        })
    }
}

/// Resolution state of one normalized symbol record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolResolution {
    /// One identity anchor establishes record identity.
    Established,
    /// No accepted evidence establishes identity.
    Unresolved,
    /// More than one identity anchor applies.
    Conflicting,
}

/// One normalized record at one index revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolRecord {
    index_revision: IndexRevision,
    identity: Option<SymbolAddress>,
    resolution: SymbolResolution,
    contributions: RecordMembers,
}

#[derive(Clone, PartialEq, Eq)]
enum RecordMembers {
    One(ContributionKey),
    Many(Box<[ContributionKey]>),
}

impl RecordMembers {
    fn as_slice(&self) -> &[ContributionKey] {
        match self {
            Self::One(key) => std::slice::from_ref(key),
            Self::Many(keys) => keys,
        }
    }
}

impl std::fmt::Debug for RecordMembers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_slice(), formatter)
    }
}

impl SymbolRecord {
    /// Constructs one normalized symbol record.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when state, identity, and members disagree.
    pub fn new(
        index_revision: IndexRevision,
        identity: Option<SymbolAddress>,
        resolution: SymbolResolution,
        contributions: Vec<ContributionKey>,
    ) -> Result<Self, RiftError> {
        let members = match <[ContributionKey; 1]>::try_from(contributions) {
            Ok([key]) => RecordMembers::One(key),
            Err(keys) => RecordMembers::Many(keys.into_boxed_slice()),
        };
        Self::with_members(index_revision, identity, resolution, members)
    }

    /// Constructs a normalized record with one provider key stored inline.
    ///
    /// # Errors
    ///
    /// Returns the same identity and resolution errors as [`Self::new`].
    pub fn singleton(
        index_revision: IndexRevision,
        identity: Option<SymbolAddress>,
        resolution: SymbolResolution,
        key: ContributionKey,
    ) -> Result<Self, RiftError> {
        Self::with_members(
            index_revision,
            identity,
            resolution,
            RecordMembers::One(key),
        )
    }

    fn with_members(
        index_revision: IndexRevision,
        identity: Option<SymbolAddress>,
        resolution: SymbolResolution,
        contributions: RecordMembers,
    ) -> Result<Self, RiftError> {
        let identity_matches = matches!(
            (resolution, identity.is_some()),
            (SymbolResolution::Established, true)
                | (
                    SymbolResolution::Unresolved | SymbolResolution::Conflicting,
                    false
                )
        );
        if !identity_matches
            || matches!(&contributions, RecordMembers::Many(keys) if keys.is_empty())
        {
            return errors::core::contribution_invalid_record()
                .field("symbol_record")
                .fail();
        }
        Ok(Self {
            index_revision,
            identity,
            resolution,
            contributions,
        })
    }

    /// Returns index revision.
    #[must_use]
    pub const fn index_revision(&self) -> IndexRevision {
        self.index_revision
    }

    /// Returns stable identity when established.
    #[must_use]
    pub const fn identity(&self) -> Option<&SymbolAddress> {
        self.identity.as_ref()
    }

    /// Returns resolution state.
    #[must_use]
    pub const fn resolution(&self) -> SymbolResolution {
        self.resolution
    }

    /// Returns associated Contribution keys.
    #[must_use]
    pub fn contributions(&self) -> &[ContributionKey] {
        self.contributions.as_slice()
    }
}

/// Stable Contribution validation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContributionViolation {
    /// Portable name is empty, oversized, or contains control text.
    InvalidName,
    /// Language identity does not use canonical lowercase syntax.
    InvalidLanguage,
    /// Exact kind does not use provider-kind syntax.
    InvalidKind,
    /// Source range is empty or reversed.
    InvalidSourceRange,
    /// Source location and source kind disagree.
    InvalidOrigin,
    /// Identity anchor has no exact source binding.
    UnboundIdentity,
    /// Portable facts exceed their count bound.
    TooManyFacts,
    /// Equivalence evidence exceeds its count bound.
    TooMuchEvidence,
    /// Provider-specific facts exceed count or byte bound.
    TooManyNamespacedFacts,
    /// Provider-specific fact key is not reverse-domain syntax.
    InvalidNamespace,
    /// Reference targets are empty, duplicated, or oversized.
    InvalidReference,
    /// Portable kinds contain duplicates.
    DuplicateFact,
    /// Normalized record state, identity, or members disagree.
    InvalidRecord,
}

fn validate_contribution(contribution: &ContributionMaterial) -> Result<(), RiftError> {
    if let Some(facts) = &contribution.facts {
        validate_portable_facts(facts)?;
    }
    validate_source_and_origin(contribution)?;
    validate_evidence(contribution)?;
    if contribution.additional().references.len() > CONTRIBUTION_FACTS_MAX
        || contribution.additional().edges.len() > CONTRIBUTION_FACTS_MAX
    {
        return errors::core::contribution_too_many_facts()
            .field("references")
            .fail();
    }
    validate_namespaced(&contribution.additional().namespaced)
}

fn validate_portable_facts(facts: &PortableSymbolFacts) -> Result<(), RiftError> {
    if !is_portable_name(facts.name()) || !is_portable_name(facts.qualified_name()) {
        return errors::core::contribution_invalid_name()
            .field("facts.name")
            .fail();
    }
    if !valid_language(facts.language()) {
        return errors::core::contribution_invalid_language()
            .field("facts.language")
            .fail();
    }
    if !facts.kind().is_valid() {
        return errors::core::contribution_invalid_kind()
            .field("facts.kind")
            .fail();
    }
    let counts = [
        facts.class.kinds.len(),
        facts.class.modifiers.len(),
        facts.class.types.len(),
        facts.signatures_slice().len(),
        facts.documentation_blocks().len(),
    ];
    if counts
        .into_iter()
        .any(|count| count > CONTRIBUTION_FACTS_MAX)
    {
        return errors::core::contribution_too_many_facts()
            .field("facts")
            .fail();
    }
    let unique: BTreeSet<_> = facts.class.kinds.iter().copied().collect();
    if unique.len() != facts.class.kinds.len() {
        return errors::core::contribution_duplicate_fact()
            .field("facts.kinds")
            .fail();
    }
    Ok(())
}

fn validate_source_and_origin(contribution: &ContributionMaterial) -> Result<(), RiftError> {
    if contribution.source.is_none()
        && let Some(anchor) = &contribution.identity_anchor
        && contribution
            .facts
            .as_ref()
            .is_some_and(|facts| facts.language() != &anchor.language())
    {
        return errors::core::contribution_invalid_language()
            .field("identity_anchor")
            .fail();
    }
    let synthetic = contribution.origin.source_kind == SourceKind::Synthetic;
    if contribution.source.is_some() && synthetic {
        return errors::core::contribution_invalid_origin()
            .field("source")
            .fail();
    }
    Ok(())
}

fn validate_evidence(contribution: &ContributionMaterial) -> Result<(), RiftError> {
    if contribution.additional().equivalence.len() > CONTRIBUTION_EVIDENCE_MAX {
        return errors::core::contribution_too_much_evidence()
            .field("equivalence")
            .fail();
    }
    Ok(())
}

fn validate_namespaced(namespaced: &Extensions) -> Result<(), RiftError> {
    if namespaced.0.len() > CONTRIBUTION_NAMESPACES_MAX {
        return errors::core::contribution_too_many_namespaced_facts()
            .field("namespaced")
            .fail();
    }
    for (key, value) in &namespaced.0 {
        validate_namespace(key)?;
        let bytes = serde_json::to_vec(value).map_err(|_| {
            errors::core::contribution_too_many_namespaced_facts()
                .field("namespaced.data")
                .error()
        })?;
        if bytes.len() > CONTRIBUTION_NAMESPACE_BYTES_MAX {
            return errors::core::contribution_too_many_namespaced_facts()
                .field("namespaced.data")
                .fail();
        }
    }
    Ok(())
}

fn validate_namespace(key: &ExtensionKey) -> Result<(), RiftError> {
    if valid_namespace(&key.0) {
        return Ok(());
    }
    errors::core::contribution_invalid_namespace()
        .field("namespaced.key")
        .fail()
}

/// Whether the Contribution contract accepts `value` as a portable name:
/// nonempty and free of control characters.
#[must_use]
pub fn is_portable_name(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(char::is_control)
}

fn valid_language(language: &Language) -> bool {
    is_canonical_ascii_name(&language.name, 64, b"._-")
        && language
            .dialect
            .as_deref()
            .is_none_or(|dialect| is_canonical_ascii_name(dialect, 64, b"._-"))
}

fn valid_namespace(value: &str) -> bool {
    let Some((prefix, field)) = value.rsplit_once('.') else {
        return false;
    };
    let prefix_valid = !prefix.is_empty()
        && prefix.contains(['.', '-'])
        && prefix.split(['.', '-']).all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        });
    let mut field_bytes = field.bytes();
    let field_valid = field_bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic())
        && field_bytes.all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte));
    prefix_valid && field_valid
}

/// Finds each supplied fact's position in the complete normalized array.
///
/// Repeated facts retain the first matching position and supplied order.
///
/// # Errors
/// Returns the caller's registered failure when a supplied fact is absent.
pub fn fact_indices<T: PartialEq>(
    combined: &[T],
    supplied: &[T],
    missing: impl Fn() -> rift_error::RiftError,
) -> Result<Vec<u64>, rift_error::RiftError> {
    supplied
        .iter()
        .map(|fact| {
            combined
                .iter()
                .position(|value| value == fact)
                .and_then(|index| u64::try_from(index).ok())
                .ok_or_else(&missing)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rift_protocol::read::{
        ExactKind, ExtensionKey, ExtensionValue, Extensions, Language, SourceKind, SourceLocation,
        SymbolKind,
    };
    use serde_json::json;

    use super::{
        CONTRIBUTION_EVIDENCE_MAX, CONTRIBUTION_FACTS_MAX, CONTRIBUTION_NAMESPACE_BYTES_MAX,
        CONTRIBUTION_NAMESPACES_MAX, Contribution, ContributionEdge, ContributionKey,
        ContributionOrigin, ContributionReference, EdgeKind, EquivalenceEvidence,
        PortableSymbolFacts, ReferenceRole, SemanticReference, SourceApplicability, SourceRange,
        SymbolRecord, SymbolResolution,
    };
    use crate::{
        IndexRevision, ProviderId, ProviderRevision, ProviderSymbolId, SourcePath,
        SourceResolverId, SourceRevision, SourceUnitId, TreeRevision,
    };
    use rift_protocol::identity::SymbolAddress;

    fn provider(value: &str) -> ProviderId {
        ProviderId::new(value).expect("provider")
    }

    fn provider_symbol(value: &str) -> ProviderSymbolId {
        ProviderSymbolId::new(value).expect("provider symbol")
    }

    fn publication(value: u64) -> ProviderRevision {
        ProviderRevision::new(value).expect("provider revision")
    }

    fn source_revision(value: u64) -> SourceRevision {
        SourceRevision::new(value).expect("source revision")
    }

    fn tree_revision(value: u64) -> TreeRevision {
        TreeRevision::new(value).expect("tree revision")
    }

    fn source_unit() -> SourceUnitId {
        SourceUnitId::new(
            SourceResolverId::new("project").expect("resolver"),
            SourcePath::new("src/lib.rs").expect("source path"),
        )
        .expect("source unit")
    }

    fn origin() -> ContributionOrigin {
        ContributionOrigin::new(
            Some(SourceLocation::Project { package: None }),
            SourceKind::Authored,
        )
        .expect("origin")
    }

    fn facts() -> PortableSymbolFacts {
        PortableSymbolFacts::new(
            Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            "Beacon",
            "Beacon",
            ExactKind("struct".to_owned()),
        )
        .kinds(vec![SymbolKind::Type, SymbolKind::Public])
        .visibility("pub")
        .signatures(Vec::new())
        .documentation(Vec::new())
    }

    fn contribution() -> Contribution {
        let binding =
            super::DeclarationBinding::new(source_unit(), SourceRange::new(0, 12).expect("range"));
        Contribution::builder(
            ContributionKey::new(
                provider("syntax"),
                publication(1),
                provider_symbol("Beacon"),
            ),
            SourceApplicability::Exact {
                source_revision: source_revision(1),
                tree_revision: tree_revision(1),
            },
            facts(),
            origin(),
        )
        .source(binding)
        .identity_anchor(
            SymbolAddress::parse("rift://symbol/rust/src/lib.rs#Beacon").expect("symbol"),
        )
        .build()
        .expect("contribution")
    }

    #[test]
    fn declaration_text_is_shared_and_charged_once() {
        use get_size2::{GetSize as _, StandardTracker};
        let plain = facts();
        assert!(size_of::<PortableSymbolFacts>() <= size_of::<[usize; 8]>());
        let documented = plain.clone().documentation(vec![super::Documentation {
            format: super::DocumentationFormat::Plain,
            text: "A beacon".to_owned(),
        }]);
        let (held, tracker) = documented.get_heap_size_with_tracker(StandardTracker::new());
        assert!(held > plain.get_heap_size());
        let copy = documented.clone();
        assert_eq!(copy.get_heap_size_with_tracker(tracker).0, 0);
        assert_eq!(copy.documentation(Vec::new()), plain);
        assert_eq!(documented.documentation_blocks()[0].text, "A beacon");
    }

    #[test]
    fn exact_carry_shares_admitted_material_and_charges_its_heap_once() {
        use get_size2::{GetSize as _, StandardTracker};

        let prior = contribution();
        let held = (source_revision(1), tree_revision(1));
        let current = (publication(2), source_revision(3), tree_revision(4));
        assert!(
            prior
                .at_exact_revision((held.0, tree_revision(9)), current)
                .is_none()
        );
        assert!(
            prior
                .at_exact_revision((source_revision(9), held.1), current)
                .is_none()
        );
        let next = prior
            .at_exact_revision(held, current)
            .expect("same held source and tree");
        assert!(std::sync::Arc::ptr_eq(&prior.material, &next.material));
        assert_eq!(prior.key().reference(), next.key().reference());
        assert_eq!(prior.key().publication(), publication(1));
        assert_eq!(next.key().publication(), current.0);
        assert!(prior.applicability().applies_to(held.0, held.1));
        assert!(next.applicability().applies_to(current.1, current.2));
        assert_ne!(prior, next);
        let (first, tracker) = prior.get_heap_size_with_tracker(StandardTracker::new());
        assert!(first >= std::mem::size_of::<super::ContributionMaterial>());
        let (key_heap, tracker) = next.key().get_heap_size_with_tracker(tracker);
        let (second, _) = next.get_size_with_tracker(tracker);
        assert_eq!(second, std::mem::size_of::<Contribution>() + key_heap);
        let independent = Contribution::fact_builder(
            prior.key().clone(),
            SourceApplicability::Independent,
            origin(),
        )
        .build()
        .expect("independent authored fact");
        assert!(independent.at_exact_revision(held, current).is_none());
    }

    #[test]
    fn contribution_builds_with_exact_source_anchor() {
        let contribution = contribution();
        let key = contribution.key();
        assert_eq!(key.reference().provider().as_str(), "syntax");
        assert_eq!(key.reference().symbol().as_str(), "Beacon");
        assert_eq!(key.publication(), publication(1));
        assert_eq!(
            contribution.applicability(),
            SourceApplicability::Exact {
                source_revision: source_revision(1),
                tree_revision: tree_revision(1),
            }
        );

        let facts = contribution.facts().expect("portable facts");
        assert_eq!(facts.language().name, "rust");
        assert_eq!(facts.name(), "Beacon");
        assert_eq!(facts.qualified_name(), "Beacon");
        assert_eq!(facts.kind().0, "struct");
        assert_eq!(
            facts.symbol_kinds(),
            &[SymbolKind::Type, SymbolKind::Public]
        );
        assert_eq!(facts.visibility_spelling(), Some("pub"));
        assert!(facts.signatures_slice().is_empty());
        assert!(facts.documentation_blocks().is_empty());

        let origin = contribution.origin();
        assert!(origin.location().is_some());
        assert_eq!(origin.source_kind(), SourceKind::Authored);

        let source = contribution.source().expect("source");
        assert_eq!(source.unit(), &source_unit());
        assert_eq!(source.range().start(), 0);
        assert_eq!(source.range().end(), 12);
        assert!(contribution.identity_anchor().is_some());
        assert!(contribution.equivalence().is_empty());
        assert!(contribution.namespaced().0.is_empty());
    }

    #[test]
    fn applicability_matches_exact_revisions_and_accepts_independent_facts() {
        let exact = SourceApplicability::Exact {
            source_revision: source_revision(2),
            tree_revision: tree_revision(3),
        };
        assert!(exact.applies_to(source_revision(2), tree_revision(3)));
        assert!(!exact.applies_to(source_revision(2), tree_revision(4)));
        assert!(SourceApplicability::Independent.applies_to(source_revision(9), tree_revision(9)));
    }

    #[test]
    fn project_origins_share_the_package_free_location() {
        let first = origin();
        let second = origin();
        let location = first.location().expect("project location");
        assert_eq!(location, &SourceLocation::Project { package: None });
        assert!(std::ptr::eq(
            location,
            second.location().expect("second project location"),
        ));
        assert_eq!(get_size2::GetSize::get_heap_size(&first), 0);

        let external = SourceLocation::External {};
        let other = ContributionOrigin::new(Some(external.clone()), SourceKind::Authored)
            .expect("external origin");
        assert_eq!(other.location(), Some(&external));
        assert!(get_size2::GetSize::get_heap_size(&other) >= std::mem::size_of::<SourceLocation>());
    }

    #[test]
    fn a_stored_range_is_empty_only_at_the_start_of_its_unit() {
        assert_eq!(
            SourceRange::restore(0, 0).expect("empty unit"),
            SourceRange::empty()
        );
        assert_eq!(
            SourceRange::restore(1, 4).expect("range"),
            SourceRange::new(1, 4).expect("range")
        );
        for (start, end) in [(4, 4), (4, 1)] {
            let error = SourceRange::restore(start, end).expect_err("empty or reversed range");
            assert_eq!(
                error.slug().as_str(),
                "rift.core.contribution_invalid_source_range"
            );
        }
    }

    #[test]
    fn invalid_ranges_and_origins_name_their_fields() {
        assert_eq!(SourceRange::empty().start(), 0);
        assert_eq!(SourceRange::empty().end(), 0);
        let range_error = SourceRange::new(4, 4).expect_err("empty range");
        assert_eq!(
            range_error.slug().as_str(),
            "rift.core.contribution_invalid_source_range"
        );
        assert_eq!(
            range_error
                .context()
                .find(|(key, _)| *key == "field")
                .map(|(_, value)| value)
                .expect("field evidence"),
            "source.range"
        );
        assert_eq!(
            range_error
                .context()
                .next()
                .map(|(key, _)| key)
                .expect("field evidence"),
            "field"
        );
        assert!(range_error.to_string().contains("source.range"));

        let origin_error =
            ContributionOrigin::new(None, SourceKind::Authored).expect_err("missing location");
        assert_eq!(
            origin_error.slug().as_str(),
            "rift.core.contribution_invalid_origin"
        );
        assert_eq!(
            origin_error
                .context()
                .find(|(key, _)| *key == "field")
                .map(|(_, value)| value)
                .expect("field evidence"),
            "origin"
        );
    }

    #[test]
    fn source_binding_and_identity_require_matching_origin() {
        let synthetic =
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("synthetic origin");
        let error = SymbolAddress::parse("rust:Beacon").expect_err("noncanonical FQDN");
        assert_eq!(error.slug().as_str(), "rift.core.symbol_fqdn_invalid");

        let source =
            super::DeclarationBinding::new(source_unit(), SourceRange::new(0, 12).expect("range"));
        let error = Contribution::builder(
            ContributionKey::new(
                provider("syntax"),
                publication(1),
                provider_symbol("Beacon"),
            ),
            SourceApplicability::Independent,
            facts(),
            synthetic,
        )
        .source(source)
        .build()
        .expect_err("synthetic source binding");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.contribution_invalid_origin"
        );
    }

    #[test]
    fn test_source_less_identity_anchors_keep_owner_and_language() {
        for address in [
            "rift://symbol/rust/Beacon",
            "rift://symbol/rust/core#Beacon",
            "rift://symbol/rust/tokio#Beacon",
        ] {
            let identity = SymbolAddress::parse(address).expect("canonical identity");
            let contribution = Contribution::builder(
                ContributionKey::new(provider("lsp"), publication(1), provider_symbol("Beacon")),
                SourceApplicability::Independent,
                facts(),
                ContributionOrigin::new(None, SourceKind::Synthetic).expect("synthetic origin"),
            )
            .identity_anchor(identity.clone())
            .build()
            .expect("source-less canonical identity anchor");
            assert!(contribution.source().is_none());
            assert_eq!(contribution.identity_anchor(), Some(&identity));
            assert_eq!(contribution.facts().expect("facts").language().name, "rust");
        }
    }

    #[test]
    fn test_source_less_identity_anchor_refuses_conflicting_language() {
        let error = Contribution::builder(
            ContributionKey::new(provider("lsp"), publication(1), provider_symbol("Beacon")),
            SourceApplicability::Independent,
            facts(),
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("synthetic origin"),
        )
        .identity_anchor(SymbolAddress::parse("rift://symbol/python/Beacon").expect("identity"))
        .build()
        .expect_err("conflicting language");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.contribution_invalid_language"
        );
    }

    #[test]
    fn test_source_less_identity_anchor_without_presentation_remains_validated() {
        let identity = SymbolAddress::parse("rift://symbol/rust/Beacon").expect("identity");
        let contribution = Contribution::fact_builder(
            ContributionKey::new(provider("lsp"), publication(1), provider_symbol("Beacon")),
            SourceApplicability::Independent,
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("synthetic origin"),
        )
        .identity_anchor(identity.clone())
        .build()
        .expect("identity without presentation");
        assert!(contribution.facts().is_none());
        assert!(contribution.source().is_none());
        assert_eq!(contribution.identity_anchor(), Some(&identity));
    }

    #[test]
    fn revision_independent_authored_fact_can_remain_unbound() {
        let contribution = Contribution::builder(
            ContributionKey::new(provider("docs"), publication(1), provider_symbol("Beacon")),
            SourceApplicability::Independent,
            facts(),
            origin(),
        )
        .build()
        .expect("unbound authored contribution");
        assert!(contribution.source().is_none());
        assert_eq!(
            contribution.applicability(),
            SourceApplicability::Independent
        );
    }

    #[test]
    fn namespaced_fact_does_not_require_portable_facts() {
        let namespaced = Extensions(BTreeMap::from([(
            ExtensionKey("org.rift.history".to_owned()),
            ExtensionValue {
                data: json!({"commit": "abc123"}),
            },
        )]));
        let contribution = Contribution::fact_builder(
            ContributionKey::new(provider("git"), publication(1), provider_symbol("abc123")),
            SourceApplicability::Independent,
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("origin"),
        )
        .namespaced(namespaced.clone())
        .build()
        .expect("namespaced fact");

        assert!(contribution.facts().is_none());
        assert_eq!(contribution.namespaced(), &namespaced);
        let bytes = contribution.namespaced_material_bytes();
        assert!(bytes > 0 && bytes < usize::MAX);
        assert_eq!(contribution.clone(), contribution);
        assert!(get_size2::GetSize::get_heap_size(&contribution) >= bytes);
    }

    #[test]
    fn duplicate_kinds_are_refused() {
        let duplicate = facts().kinds(vec![SymbolKind::Type, SymbolKind::Type]);
        let error = Contribution::builder(
            ContributionKey::new(
                provider("syntax"),
                publication(1),
                provider_symbol("Beacon"),
            ),
            SourceApplicability::Independent,
            duplicate,
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("synthetic origin"),
        )
        .build()
        .expect_err("duplicate kinds");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.contribution_duplicate_fact"
        );
    }

    #[test]
    fn portable_fact_validation_covers_names_language_kind_and_bounds() {
        let cases = [
            (
                PortableSymbolFacts::new(
                    Language {
                        name: "rust".to_owned(),
                        dialect: None,
                    },
                    "",
                    "Beacon",
                    ExactKind("struct".to_owned()),
                ),
                "rift.core.contribution_invalid_name",
            ),
            (
                PortableSymbolFacts::new(
                    Language {
                        name: "Rust".to_owned(),
                        dialect: None,
                    },
                    "Beacon",
                    "Beacon",
                    ExactKind("struct".to_owned()),
                ),
                "rift.core.contribution_invalid_language",
            ),
            (
                PortableSymbolFacts::new(
                    Language {
                        name: "rust".to_owned(),
                        dialect: Some("Rust".to_owned()),
                    },
                    "Beacon",
                    "Beacon",
                    ExactKind("struct".to_owned()),
                ),
                "rift.core.contribution_invalid_language",
            ),
            (
                PortableSymbolFacts::new(
                    Language {
                        name: "rust".to_owned(),
                        dialect: None,
                    },
                    "Beacon",
                    "Beacon",
                    ExactKind("9struct".to_owned()),
                ),
                "rift.core.contribution_invalid_kind",
            ),
        ];
        for (facts, expected_slug) in cases {
            let error = Contribution::builder(
                ContributionKey::new(provider("docs"), publication(1), provider_symbol("Beacon")),
                SourceApplicability::Independent,
                facts,
                ContributionOrigin::new(None, SourceKind::Synthetic).expect("synthetic origin"),
            )
            .build()
            .expect_err("invalid portable facts");
            assert_eq!(error.slug().as_str(), expected_slug);
        }

        let error = Contribution::builder(
            ContributionKey::new(provider("docs"), publication(1), provider_symbol("Beacon")),
            SourceApplicability::Independent,
            facts().kinds(vec![SymbolKind::Type; CONTRIBUTION_FACTS_MAX + 1]),
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("synthetic origin"),
        )
        .build()
        .expect_err("portable fact bound");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.contribution_too_many_facts"
        );
    }

    #[test]
    fn namespace_keys_counts_and_bytes_are_validated() {
        let build = |map| {
            Contribution::builder(
                ContributionKey::new(provider("docs"), publication(1), provider_symbol("Beacon")),
                SourceApplicability::Independent,
                facts(),
                ContributionOrigin::new(None, SourceKind::Synthetic).expect("synthetic origin"),
            )
            .namespaced(Extensions(map))
            .build()
        };

        let mut invalid_key = BTreeMap::new();
        invalid_key.insert(
            ExtensionKey("Bad".to_owned()),
            ExtensionValue {
                data: json!({"value": true}),
            },
        );
        let error = build(invalid_key).expect_err("invalid namespace");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.contribution_invalid_namespace"
        );

        let mut oversized = BTreeMap::new();
        oversized.insert(
            ExtensionKey("com.example.field".to_owned()),
            ExtensionValue {
                data: json!("x".repeat(CONTRIBUTION_NAMESPACE_BYTES_MAX)),
            },
        );
        let error = build(oversized).expect_err("oversized namespace value");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.contribution_too_many_namespaced_facts"
        );

        let too_many = (0..=CONTRIBUTION_NAMESPACES_MAX)
            .map(|index| {
                (
                    ExtensionKey(format!("com.example.field{index}")),
                    ExtensionValue { data: json!(null) },
                )
            })
            .collect();
        let error = build(too_many).expect_err("namespace count bound");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.contribution_too_many_namespaced_facts"
        );
    }

    #[test]
    fn evidence_count_is_bounded() {
        let target = ContributionReference::new(provider("other"), provider_symbol("Beacon"));
        let evidence = vec![EquivalenceEvidence::Candidate(target); CONTRIBUTION_EVIDENCE_MAX + 1];
        let error = Contribution::builder(
            ContributionKey::new(provider("docs"), publication(1), provider_symbol("Beacon")),
            SourceApplicability::Independent,
            facts(),
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("synthetic origin"),
        )
        .equivalence(evidence)
        .build()
        .expect_err("evidence bound");
        assert_eq!(
            error.slug().as_str(),
            "rift.core.contribution_too_much_evidence"
        );
    }

    #[test]
    fn references_and_edges_are_validated_and_retained() {
        let target = ContributionReference::new(provider("syntax"), provider_symbol("Beacon"));
        let binding =
            super::DeclarationBinding::new(source_unit(), SourceRange::new(20, 26).expect("range"));
        let duplicate = SemanticReference::new(
            binding.clone(),
            ReferenceRole::Read,
            vec![target.clone(), target.clone()],
        )
        .expect_err("duplicate target");
        assert_eq!(
            duplicate.slug().as_str(),
            "rift.core.contribution_invalid_reference"
        );

        let reference = SemanticReference::new(binding, ReferenceRole::Call, vec![target.clone()])
            .expect("reference");
        let edge = ContributionEdge::new(EdgeKind::Implementation, target);
        let value = Contribution::builder(
            ContributionKey::new(
                provider("native"),
                publication(1),
                provider_symbol("Caller"),
            ),
            SourceApplicability::Independent,
            facts(),
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("origin"),
        )
        .references(vec![reference])
        .edges(vec![edge])
        .build()
        .expect("contribution");
        assert_eq!(value.references()[0].role(), ReferenceRole::Call);
        assert_eq!(value.edges()[0].kind(), EdgeKind::Implementation);
    }

    #[test]
    fn reference_and_edge_counts_accept_the_bound_and_refuse_one_more() {
        // Issue #535: both collections must retain the count-bound refusal evidence.
        let target = ContributionReference::new(provider("syntax"), provider_symbol("Beacon"));
        let binding =
            super::DeclarationBinding::new(source_unit(), SourceRange::new(20, 26).expect("range"));
        let reference = SemanticReference::new(binding, ReferenceRole::Call, vec![target.clone()])
            .expect("reference");
        let edge = ContributionEdge::new(EdgeKind::Implementation, target);
        let build = |references, edges| {
            Contribution::fact_builder(
                ContributionKey::new(
                    provider("native"),
                    publication(1),
                    provider_symbol("Caller"),
                ),
                SourceApplicability::Independent,
                ContributionOrigin::new(None, SourceKind::Synthetic).expect("origin"),
            )
            .references(references)
            .edges(edges)
            .build()
        };
        let accepted = build(
            vec![reference.clone(); CONTRIBUTION_FACTS_MAX],
            vec![edge.clone(); CONTRIBUTION_FACTS_MAX],
        )
        .expect("counts at the bound are accepted");
        assert_eq!(accepted.references().len(), CONTRIBUTION_FACTS_MAX);
        assert_eq!(accepted.edges().len(), CONTRIBUTION_FACTS_MAX);
        for (references, edges) in [
            (vec![reference; CONTRIBUTION_FACTS_MAX + 1], Vec::new()),
            (Vec::new(), vec![edge; CONTRIBUTION_FACTS_MAX + 1]),
        ] {
            let error = build(references, edges).expect_err("count exceeds the bound");
            assert_eq!(
                error.slug().as_str(),
                "rift.core.contribution_too_many_facts"
            );
            assert_eq!(
                error.context().collect::<Vec<_>>(),
                [("field", "references".to_owned())]
            );
            assert!(std::error::Error::source(&error).is_none());
        }
    }

    #[test]
    fn singleton_record_stores_its_key_inline_and_charges_only_owned_members() {
        use get_size2::{GetSize as _, StandardTracker};
        let key = contribution().key().clone();
        let revision = IndexRevision::new(2).expect("revision");
        let single =
            SymbolRecord::singleton(revision, None, SymbolResolution::Unresolved, key.clone())
                .expect("one key");
        let accepted = SymbolRecord::new(
            revision,
            None,
            SymbolResolution::Unresolved,
            vec![key.clone()],
        )
        .expect("ordinary one-key record");
        assert_eq!(single, accepted);
        assert_eq!(single.contributions(), std::slice::from_ref(&key));
        let multi = SymbolRecord::new(
            revision,
            None,
            SymbolResolution::Unresolved,
            vec![key.clone(), key.clone()],
        )
        .expect("multi-key record");
        assert_eq!(multi.contributions(), [key.clone(), key.clone()]);
        let (_, tracker) = key.get_heap_size_with_tracker(StandardTracker::default());
        let (key_heap, tracker) = key.get_heap_size_with_tracker(tracker);
        let (single_bytes, tracker) = single.get_heap_size_with_tracker(tracker);
        assert_eq!(single_bytes, key_heap);
        assert_eq!(
            multi.get_heap_size_with_tracker(tracker).0,
            2 * (std::mem::size_of::<ContributionKey>() + key_heap)
        );
        assert!(
            std::mem::size_of::<super::RecordMembers>()
                < std::mem::size_of::<Vec<ContributionKey>>()
                    + std::mem::size_of::<ContributionKey>()
        );
    }

    #[test]
    fn symbol_record_state_requires_matching_identity() {
        let key = contribution().key().clone();
        let index_revision = IndexRevision::new(1).expect("index revision");
        let identity =
            SymbolAddress::parse("rift://symbol/rust/src/lib.rs#Beacon").expect("symbol");
        let record = SymbolRecord::new(
            index_revision,
            Some(identity.clone()),
            SymbolResolution::Established,
            vec![key.clone()],
        )
        .expect("established record");
        assert_eq!(record.index_revision(), index_revision);
        assert_eq!(record.identity(), Some(&identity));
        assert_eq!(record.resolution(), SymbolResolution::Established);
        assert_eq!(record.contributions(), std::slice::from_ref(&key));

        let unresolved = SymbolRecord::new(
            index_revision,
            None,
            SymbolResolution::Unresolved,
            vec![key.clone()],
        )
        .expect("unresolved record");
        assert_eq!(unresolved.resolution(), SymbolResolution::Unresolved);

        let invalid = SymbolRecord::new(
            index_revision,
            Some(identity),
            SymbolResolution::Conflicting,
            vec![key.clone()],
        )
        .expect_err("conflicting record with identity");
        assert_eq!(
            invalid.slug().as_str(),
            "rift.core.contribution_invalid_record"
        );
        assert_eq!(
            invalid
                .context()
                .find(|(key, _)| *key == "field")
                .map(|(_, value)| value)
                .expect("field evidence"),
            "symbol_record"
        );

        let empty = SymbolRecord::new(
            index_revision,
            None,
            SymbolResolution::Unresolved,
            Vec::new(),
        )
        .expect_err("record without contributions");
        assert_eq!(
            empty.slug().as_str(),
            "rift.core.contribution_invalid_record"
        );
    }
}

#[cfg(test)]
mod fact_indices_tests {
    use std::cell::Cell;

    #[test]
    fn fact_indices_preserve_full_array_positions_and_failure_factory() {
        let calls = Cell::new(0);
        let missing = || {
            calls.set(calls.get() + 1);
            rift_error::errors::analysis::package_provider_failed()
                .package("captured fixture")
                .error()
        };
        assert_eq!(
            super::fact_indices(
                &["implementation", "first", "second"],
                &["second", "first", "second"],
                missing
            )
            .expect("retained facts"),
            [2, 1, 2]
        );
        assert_eq!(calls.get(), 0);
        assert!(super::fact_indices(&["first"], &["absent"], missing).is_err());
        assert_eq!(calls.get(), 1);
        assert!(
            super::fact_indices::<&str>(&[], &[], missing)
                .expect("source-less binding has no facts")
                .is_empty()
        );
        assert_eq!(calls.get(), 1);
    }
}

#[cfg(test)]
mod candidate_tests;
