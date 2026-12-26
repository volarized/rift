mod admitted;
mod file_rows;
mod records;
mod syntax_unit;
pub use self::file_rows::{FileRuns, LayeredRun, RowLayer};
use self::records::Records;
pub use syntax_unit::{NormalizedSyntaxUnit, SyntaxUnitKey, SyntaxUnitReceipt, VerifiedSyntaxUnit};

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock, Weak};

use rift_core::{
    Contribution, ContributionKey, ContributionReference, DeclarationBinding, EdgeKind,
    EquivalenceEvidence, IndexRevision, ReferenceRole, SourceApplicability, SourceRevision,
    SourceUnitId, SymbolKind, SymbolRecord, SymbolResolution, TreeRevision,
};
use rift_protocol::identity::SymbolAddress;

use rift_error::RiftError;

use crate::PublicationSet;

/// Result of one association rule that did not establish identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssociationState {
    /// Provider supplied target only for retrieval or ranking.
    Candidate,
    /// Explicit target is absent from captured publications.
    TargetUnavailable,
    /// Accepted evidence joins distinct established identities.
    Conflicting,
}

/// One retained association that normalization did not accept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssociationCandidate {
    source: ContributionReference,
    target: ContributionReference,
    state: AssociationState,
}

/// Target retained after normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NormalizedTarget {
    /// Target record has established workspace identity.
    Symbol(SymbolAddress),
    /// Target remains provider-local.
    Contribution(ContributionReference),
}

/// One Edge in a captured normalized graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedEdge {
    index_revision: IndexRevision,
    source: ContributionKey,
    kind: EdgeKind,
    target: NormalizedTarget,
    derivation: Option<rift_protocol::read::EdgeDerivation>,
    occurrence: Option<DeclarationBinding>,
    target_source: Option<Box<DeclarationBinding>>,
}

impl NormalizedEdge {
    /// Returns the provider's supplied derivation without inferring it from the kind.
    #[must_use]
    pub const fn derivation(&self) -> Option<rift_protocol::read::EdgeDerivation> {
        self.derivation
    }

    /// Returns the original physical occurrence, when supplied.
    #[must_use]
    pub const fn occurrence(&self) -> Option<&DeclarationBinding> {
        self.occurrence.as_ref()
    }
    /// Returns the exact target binding when supplied.
    #[must_use]
    pub fn target_source(&self) -> Option<&DeclarationBinding> {
        self.target_source.as_deref()
    }

    /// Returns captured index revision.
    #[must_use]
    pub const fn index_revision(&self) -> IndexRevision {
        self.index_revision
    }

    /// Returns Contribution supplying Edge.
    #[must_use]
    pub const fn source(&self) -> &ContributionKey {
        &self.source
    }

    /// Returns portable Edge kind.
    #[must_use]
    pub const fn kind(&self) -> EdgeKind {
        self.kind
    }

    /// Returns normalized target.
    #[must_use]
    pub const fn target(&self) -> &NormalizedTarget {
        &self.target
    }
}

/// One Reference in a captured normalized graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedReference {
    index_revision: IndexRevision,
    source: ContributionKey,
    binding: DeclarationBinding,
    role: ReferenceRole,
    targets: Vec<NormalizedTarget>,
}

impl NormalizedReference {
    /// Returns captured index revision.
    #[must_use]
    pub const fn index_revision(&self) -> IndexRevision {
        self.index_revision
    }

    /// Returns Contribution supplying Reference.
    #[must_use]
    pub const fn source(&self) -> &ContributionKey {
        &self.source
    }

    /// Returns source occurrence.
    #[must_use]
    pub const fn binding(&self) -> &DeclarationBinding {
        &self.binding
    }

    /// Returns portable role.
    #[must_use]
    pub const fn role(&self) -> ReferenceRole {
        self.role
    }

    /// Returns normalized targets.
    #[must_use]
    pub fn targets(&self) -> &[NormalizedTarget] {
        &self.targets
    }
}

/// Contributions available at one source position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    index_revision: IndexRevision,
    unit: SourceUnitId,
    position: u64,
    contributions: Vec<ContributionKey>,
}

impl Scope {
    /// Returns captured index revision.
    #[must_use]
    pub const fn index_revision(&self) -> IndexRevision {
        self.index_revision
    }

    /// Returns source unit.
    #[must_use]
    pub const fn unit(&self) -> &SourceUnitId {
        &self.unit
    }

    /// Returns UTF-8 byte position.
    #[must_use]
    pub const fn position(&self) -> u64 {
        self.position
    }

    /// Returns available Contributions.
    #[must_use]
    pub fn contributions(&self) -> &[ContributionKey] {
        &self.contributions
    }
}

impl AssociationCandidate {
    fn new(
        source: ContributionReference,
        target: ContributionReference,
        state: AssociationState,
    ) -> Self {
        Self {
            source,
            target,
            state,
        }
    }

    /// Returns Contribution supplying association.
    #[must_use]
    pub const fn source(&self) -> &ContributionReference {
        &self.source
    }

    /// Returns association target.
    #[must_use]
    pub const fn target(&self) -> &ContributionReference {
        &self.target
    }

    /// Returns retained association state.
    #[must_use]
    pub const fn state(&self) -> AssociationState {
        self.state
    }
}

/// Immutable normalized graph for one captured index revision.
#[derive(Debug)]
pub struct NormalizedGraph {
    index_revision: IndexRevision,
    source_revision: SourceRevision,
    tree_revision: TreeRevision,
    publications: Arc<PublicationSet>,
    records: Records,
    records_by_contribution: BTreeMap<ContributionReference, usize>,
    ordinals: Option<admitted::RecordOrdinals>,
    group_work: (&'static str, usize),
    carried_membership: Option<CarriedMembership>,
    candidates: Vec<AssociationCandidate>,
    references: Vec<NormalizedReference>,
    edges: Vec<NormalizedEdge>,
    /// References by the file that states them, made on the first read by file.
    reference_files: OnceLock<FileRuns>,
    /// Edges by the file that states them, made on the first read by file.
    edge_files: OnceLock<FileRuns>,
    /// Candidates by the file that states their source, made on the first read by file.
    candidate_files: OnceLock<FileRuns>,
    /// Record positions by each file a record is declared in, made on the first read by
    /// file.
    record_files: OnceLock<RecordFiles>,
}

/// Record positions by source file. A record declared in several files is listed under
/// each of them.
#[derive(Debug, Default)]
struct RecordFiles {
    files: BTreeMap<SourceUnitId, Vec<usize>>,
    unfiled: Vec<usize>,
}

#[derive(Debug)]
struct CarriedMembership {
    publication: Weak<PublicationSet>,
    moved_units: BTreeSet<SourceUnitId>,
}

impl NormalizedGraph {
    /// Membership decision and number of records carried from the previous publication.
    #[must_use]
    pub const fn group_work(&self) -> (&'static str, usize) {
        self.group_work
    }

    /// Identifies the physical units where carried syntax bindings moved or membership
    /// changed. Every positive, bound provider record outside these units kept the
    /// same binding and normalized target from the exact prior publication.
    #[must_use]
    pub fn carried_units_from(
        &self,
        from: &Weak<PublicationSet>,
    ) -> Option<&BTreeSet<SourceUnitId>> {
        let carried = self.carried_membership.as_ref()?;
        carried
            .publication
            .ptr_eq(from)
            .then_some(&carried.moved_units)
    }

    /// Returns captured index revision.
    #[must_use]
    pub const fn index_revision(&self) -> IndexRevision {
        self.index_revision
    }

    /// Returns captured source revision.
    #[must_use]
    pub const fn source_revision(&self) -> SourceRevision {
        self.source_revision
    }

    /// Returns captured tree revision.
    #[must_use]
    pub const fn tree_revision(&self) -> TreeRevision {
        self.tree_revision
    }

    /// Returns immutable provider publications used for normalization.
    #[must_use]
    pub fn publications(&self) -> &Arc<PublicationSet> {
        &self.publications
    }

    /// Returns normalized records in stable Contribution order.
    #[must_use]
    pub fn records(&self) -> &[SymbolRecord] {
        self.records.as_slice()
    }

    /// Number of current normalized records.
    #[must_use]
    pub fn record_count(&self) -> usize {
        self.records.len()
    }

    /// The record segments this graph reads: its root, then one layer per later
    /// publication that added records, oldest first. A segment is shared by every graph
    /// that still reads it, so a directory over one holds for each of them. Record keys
    /// can name an earlier provider revision; identities are current.
    #[must_use]
    pub fn record_segments(&self) -> &[Arc<Vec<SymbolRecord>>] {
        self.records.segments()
    }

    /// Current position of the record at `offset` in segment `segment` of
    /// [`Self::record_segments`], absent when this graph no longer holds it.
    #[must_use]
    pub fn record_position(&self, segment: usize, offset: usize) -> Option<usize> {
        self.records.position_of(segment, offset)
    }

    /// The resolution and established identity at one current record position.
    #[must_use]
    pub fn record_state(
        &self,
        position: usize,
    ) -> Option<(SymbolResolution, Option<&SymbolAddress>)> {
        let row = self.records.template(position)?;
        Some((row.resolution(), row.identity()))
    }

    /// One current revision's record, rebinding only this record's provider keys as needed.
    #[must_use]
    pub fn record_at(&self, position: usize) -> Option<std::borrow::Cow<'_, SymbolRecord>> {
        self.records.at(position)
    }

    /// Returns the captured provider rows of a record in contribution order.
    /// An exact syntax-only singleton already has a direct provider ordinal.
    pub fn record_contributions(
        &self,
        position: usize,
    ) -> impl Iterator<Item = &Contribution> + Clone {
        self.members_with(position, crate::ProviderPublication::at)
    }

    /// The physical binding and portable facts for each current record member.
    pub fn record_member_facts(
        &self,
        position: usize,
    ) -> impl Iterator<
        Item = (
            Option<&DeclarationBinding>,
            Option<&rift_core::PortableSymbolFacts>,
        ),
    > + Clone {
        self.members_with(position, crate::ProviderPublication::template)
            .map(|member| (member.source(), member.facts()))
    }

    fn members_with<'a>(
        &'a self,
        position: usize,
        get: fn(&'a crate::ProviderPublication, usize) -> Option<&'a Contribution>,
    ) -> impl Iterator<Item = &'a Contribution> + Clone {
        let record = self.records.template(position);
        let direct = (|| {
            let [_] = record?.contributions() else {
                return None;
            };
            let root = *self.ordinals.as_ref()?.roots.get(position)?;
            get(self.publications.publications().next()?, root)
        })();
        let keys = record
            .filter(|_| direct.is_none())
            .map_or(&[][..], SymbolRecord::contributions);
        direct.into_iter().chain(keys.iter().filter_map(move |key| {
            let reference = key.reference();
            let provider = self.publications.provider(reference.provider())?;
            if !matches!(&self.records, Records::Carried(_))
                && provider.revision() != key.publication()
            {
                return None;
            }
            get(provider, provider.ordinal(reference.symbol())?)
        }))
    }

    /// Whether all current members exist and at least one contributes portable facts.
    #[must_use]
    pub fn record_assembles_facts(&self, position: usize) -> bool {
        let Some(record) = self.records.template(position) else {
            return false;
        };
        let mut found = 0;
        let mut facts = false;
        for (_, portable) in self.record_member_facts(position) {
            found += 1;
            facts |= portable.is_some();
        }
        facts && found == record.contributions().len()
    }

    /// Maps an ordinal of the sole syntax provider to its captured record position.
    #[must_use]
    pub fn syntax_record_position(&self, ordinal: usize) -> Option<usize> {
        self.ordinals.as_ref()?.records.get(ordinal).copied()
    }

    /// Returns retained candidate, unavailable, and conflicting associations.
    #[must_use]
    pub fn candidates(&self) -> &[AssociationCandidate] {
        &self.candidates
    }

    /// Returns record associated with provider-local reference.
    #[must_use]
    pub fn record_for(&self, reference: &ContributionReference) -> Option<&SymbolRecord> {
        self.record_position_for(reference)
            .and_then(|index| self.records().get(index))
    }

    /// Returns the position in [`Self::records`] of the record associated with a
    /// provider-local reference.
    ///
    /// Contributions merged into one record share its position, so a caller visiting every
    /// declaration can answer a question about the record once.
    #[must_use]
    pub fn record_position_for(&self, reference: &ContributionReference) -> Option<usize> {
        match &self.ordinals {
            Some(ordinals) => ordinals.position(&self.publications, reference),
            None => self.records_by_contribution.get(reference).copied(),
        }
    }

    /// Returns established identity associated with provider-local reference.
    #[must_use]
    pub fn identity_for(&self, reference: &ContributionReference) -> Option<&SymbolAddress> {
        self.records
            .template(self.record_position_for(reference)?)?
            .identity()
    }

    /// Returns the Contribution at the position its provider publication admitted.
    #[must_use]
    pub fn contribution(&self, key: &ContributionKey) -> Option<&Contribution> {
        self.publications.contribution(key)
    }

    /// The binding admitted by this provider revision for one provider-local declaration.
    #[must_use]
    pub fn contribution_binding(
        &self,
        reference: &ContributionReference,
        revision: rift_core::ProviderRevision,
    ) -> Option<&DeclarationBinding> {
        self.binding_row(reference, revision)
            .map(|(_, binding)| binding)
    }

    /// Returns the record position and exact binding admitted for one declaration.
    ///
    /// A syntax-only graph answers both from one provider ordinal lookup.
    #[must_use]
    pub fn bound_record_position(
        &self,
        reference: &ContributionReference,
        revision: rift_core::ProviderRevision,
    ) -> Option<(usize, &DeclarationBinding)> {
        let (ordinal, binding) = self.binding_row(reference, revision)?;
        let position = match &self.ordinals {
            Some(ordinals) => ordinals.records.get(ordinal),
            None => self.records_by_contribution.get(reference),
        };
        Some((*position?, binding))
    }

    fn binding_row(
        &self,
        reference: &ContributionReference,
        revision: rift_core::ProviderRevision,
    ) -> Option<(usize, &DeclarationBinding)> {
        let provider = self.publications.provider(reference.provider())?;
        if provider.revision() != revision {
            return None;
        }
        let ordinal = provider.ordinal(reference.symbol())?;
        Some((ordinal, provider.template(ordinal)?.source()?))
    }

    /// Ranks the declarations of one symbol, lowest first, by how they define it.
    ///
    /// A symbol can have several declarations in several files. Wherever one declaration
    /// stands for the symbol - in its presentation fields, in the order of its declarations,
    /// in the file it is counted in - the lowest rank does, and a provider's key decides
    /// between equal ranks only:
    ///
    /// - 0: a declaration that is no part of an implementation;
    /// - 1: an implementation, or a member declared in one, in a file that defines the type;
    /// - 2: an implementation, or a member declared in one, in another file.
    ///
    /// Implementations of a type no declaration defines rank with the other declarations.
    #[must_use]
    pub fn definition_ranks(&self, contributions: &[&Contribution]) -> Vec<u8> {
        let Some(implemented) = self.implemented_record(contributions) else {
            return vec![0; contributions.len()];
        };
        let defining = self.defining_units(implemented).collect();
        self.definition_ranks_among(contributions, &defining)
    }

    /// Position of the record of the type the first implementation among `contributions`
    /// implements.
    #[must_use]
    pub fn implemented_record(&self, contributions: &[&Contribution]) -> Option<usize> {
        let block = contributions
            .iter()
            .find_map(|contribution| self.implementation(contribution))?;
        self.record_position_for(block.key().reference())
    }

    /// The files that define the type the record at `position` stands for.
    pub fn defining_units(&self, position: usize) -> impl Iterator<Item = &SourceUnitId> {
        self.record_contributions(position)
            .filter(|contribution| {
                !is_implementation(contribution)
                    && contribution
                        .facts()
                        .is_some_and(|facts| facts.symbol_kinds().contains(&SymbolKind::Type))
            })
            .filter_map(|contribution| contribution.source().map(DeclarationBinding::unit))
    }

    /// [`Self::definition_ranks`] of a symbol whose type the files `defining` define, some
    /// of them held by another graph.
    #[must_use]
    pub fn definition_ranks_among(
        &self,
        contributions: &[&Contribution],
        defining: &BTreeSet<&SourceUnitId>,
    ) -> Vec<u8> {
        contributions
            .iter()
            .map(|contribution| match self.implementation(contribution) {
                Some(block) if !defining.is_empty() => {
                    let unit = block.source().map(DeclarationBinding::unit);
                    1 + u8::from(!unit.is_some_and(|unit| defining.contains(unit)))
                }
                _ => 0,
            })
            .collect()
    }

    /// The `impl` block a Contribution is, or is declared in.
    fn implementation<'graph>(
        &'graph self,
        contribution: &'graph Contribution,
    ) -> Option<&'graph Contribution> {
        if is_implementation(contribution) {
            return Some(contribution);
        }
        let container = contribution.facts()?.container_reference()?;
        self.contribution(&ContributionKey::new(
            container.provider().clone(),
            contribution.key().publication(),
            container.symbol().clone(),
        ))
        .filter(|container| is_implementation(container))
    }

    /// Returns normalized References.
    #[must_use]
    pub fn references(&self) -> &[NormalizedReference] {
        &self.references
    }

    /// Returns normalized Edges.
    #[must_use]
    pub fn edges(&self) -> &[NormalizedEdge] {
        &self.edges
    }

    /// Keeps the edges `keep` accepts and drops every record, reference and candidate: a
    /// reader of the edges of a few files holds none of the rest of the tree.
    pub fn retain_edges_only(&mut self, keep: impl Fn(&NormalizedEdge) -> bool) {
        self.edges.retain(|edge| keep(edge));
        self.edges.shrink_to_fit();
        self.records = Records::dense(Vec::new());
        self.records_by_contribution = BTreeMap::new();
        self.ordinals = None;
        self.carried_membership = None;
        self.candidates = Vec::new();
        self.references = Vec::new();
        self.reference_files = OnceLock::new();
        self.edge_files = OnceLock::new();
        self.candidate_files = OnceLock::new();
        self.record_files = OnceLock::new();
    }

    /// Positions in [`Self::references`] by the file that states each reference.
    #[must_use]
    pub fn reference_files(&self) -> &FileRuns {
        self.reference_files.get_or_init(|| {
            FileRuns::of(
                self.references
                    .iter()
                    .map(|reference| Some(reference.binding.unit())),
            )
        })
    }

    /// Positions in [`Self::edges`] by the file that states each edge: the file of its
    /// occurrence, else of the declaration its Contribution binds. An edge of a
    /// Contribution with no source binding belongs to no file.
    #[must_use]
    pub fn edge_files(&self) -> &FileRuns {
        self.edge_files
            .get_or_init(|| FileRuns::of(self.edges.iter().map(|edge| self.edge_unit(edge))))
    }

    fn edge_unit<'a>(&'a self, edge: &'a NormalizedEdge) -> Option<&'a SourceUnitId> {
        edge.occurrence
            .as_ref()
            .or_else(|| self.contribution(&edge.source)?.source())
            .map(DeclarationBinding::unit)
    }

    /// The references one file states, in graph order, borrowed from this graph.
    pub fn file_references(
        &self,
        unit: &SourceUnitId,
    ) -> impl Iterator<Item = &NormalizedReference> {
        self.reference_files()
            .file(unit)
            .iter()
            .flat_map(|rows| &self.references[rows.clone()])
    }

    /// The edges one file states, in graph order, borrowed from this graph.
    pub fn file_edges(&self, unit: &SourceUnitId) -> impl Iterator<Item = &NormalizedEdge> {
        self.edge_files()
            .file(unit)
            .iter()
            .flat_map(|rows| &self.edges[rows.clone()])
    }

    /// References of this graph read as an overlay over `base`: this graph's by file,
    /// then those of each base file this graph does not hold and `hidden` does not name.
    /// Base rows are borrowed from `base`.
    pub fn layered_references<'a>(
        &'a self,
        base: &'a Self,
        hidden: impl Fn(&SourceUnitId) -> bool + 'a,
    ) -> impl Iterator<Item = (RowLayer, &'a NormalizedReference)> {
        self.reference_files()
            .layered(base.reference_files(), hidden)
            .flat_map(move |run| {
                let rows = match run.layer {
                    RowLayer::Overlay => &self.references[run.rows],
                    RowLayer::Base => &base.references[run.rows],
                };
                rows.iter().map(move |row| (run.layer, row))
            })
    }

    /// Edges of this graph read as an overlay over `base`, as
    /// [`Self::layered_references`] reads references.
    pub fn layered_edges<'a>(
        &'a self,
        base: &'a Self,
        hidden: impl Fn(&SourceUnitId) -> bool + 'a,
    ) -> impl Iterator<Item = (RowLayer, &'a NormalizedEdge)> {
        self.edge_files()
            .layered(base.edge_files(), hidden)
            .flat_map(move |run| {
                let rows = match run.layer {
                    RowLayer::Overlay => &self.edges[run.rows],
                    RowLayer::Base => &base.edges[run.rows],
                };
                rows.iter().map(move |row| (run.layer, row))
            })
    }

    /// The file that states the declaration a provider-local reference names, absent for
    /// a declaration with no source binding or one no current publication holds.
    #[must_use]
    pub fn reference_unit(&self, reference: &ContributionReference) -> Option<&SourceUnitId> {
        let revision = self.publications.provider(reference.provider())?.revision();
        self.binding_row(reference, revision)
            .map(|(_, binding)| binding.unit())
    }

    /// The files one record is declared in, one per Contribution with a source binding.
    pub fn record_units<'a>(
        &'a self,
        record: &'a SymbolRecord,
    ) -> impl Iterator<Item = &'a SourceUnitId> {
        record
            .contributions()
            .iter()
            .filter_map(|key| Some(self.contribution(key)?.source()?.unit()))
    }

    /// Positions in [`Self::candidates`] by the file that states each candidate's source.
    #[must_use]
    pub fn candidate_files(&self) -> &FileRuns {
        self.candidate_files.get_or_init(|| {
            FileRuns::of(
                self.candidates
                    .iter()
                    .map(|candidate| self.reference_unit(&candidate.source)),
            )
        })
    }

    /// The candidates whose source one file states, in graph order, borrowed from this
    /// graph.
    pub fn file_candidates(
        &self,
        unit: &SourceUnitId,
    ) -> impl Iterator<Item = &AssociationCandidate> {
        self.candidate_files()
            .file(unit)
            .iter()
            .flat_map(|rows| &self.candidates[rows.clone()])
    }

    /// Candidates of this graph read as an overlay over `base`: this graph's by file, then
    /// those of each base file this graph does not hold and `hidden` does not name. A base
    /// candidate whose target a hidden file states is left out with it. Base rows are
    /// borrowed from `base`.
    pub fn layered_candidates<'a>(
        &'a self,
        base: &'a Self,
        hidden: &'a dyn Fn(&SourceUnitId) -> bool,
    ) -> impl Iterator<Item = (RowLayer, &'a AssociationCandidate)> {
        self.candidate_files()
            .layered(base.candidate_files(), hidden)
            .flat_map(move |run| {
                let rows = match run.layer {
                    RowLayer::Overlay => &self.candidates[run.rows],
                    RowLayer::Base => &base.candidates[run.rows],
                };
                rows.iter().map(move |row| (run.layer, row))
            })
            .filter(move |(layer, row)| {
                *layer == RowLayer::Overlay || !base.reference_unit(&row.target).is_some_and(hidden)
            })
    }

    fn record_files(&self) -> &RecordFiles {
        self.record_files.get_or_init(|| {
            let mut files = RecordFiles::default();
            for (position, record) in self.records().iter().enumerate() {
                let mut declared = false;
                for unit in self.record_units(record) {
                    declared = true;
                    match files.files.get_mut(unit) {
                        Some(rows) if rows.last() == Some(&position) => {}
                        Some(rows) => rows.push(position),
                        None => {
                            files.files.insert(unit.clone(), vec![position]);
                        }
                    }
                }
                if !declared {
                    files.unfiled.push(position);
                }
            }
            files
        })
    }

    /// Positions in [`Self::records`] of the records one file declares, in record order.
    /// A record declared in several files answers for each of them.
    #[must_use]
    pub fn file_record_positions(&self, unit: &SourceUnitId) -> &[usize] {
        self.record_files()
            .files
            .get(unit)
            .map_or(&[], Vec::as_slice)
    }

    /// The records one file declares, in record order, borrowed from this graph.
    pub fn file_records(&self, unit: &SourceUnitId) -> impl Iterator<Item = &SymbolRecord> {
        let records = self.records();
        self.file_record_positions(unit)
            .iter()
            .filter_map(|position| records.get(*position))
    }

    /// Whether a record of this graph stays visible under an overlay: no file that
    /// declares it is named by `hidden`.
    fn record_visible(
        &self,
        record: &SymbolRecord,
        hidden: &dyn Fn(&SourceUnitId) -> bool,
    ) -> bool {
        !self.record_units(record).any(hidden)
    }

    /// Records of this graph read as an overlay over `base`: every record of this graph
    /// in record order, then the base's by file, then the base's that no file declares.
    /// `hidden` names every file the overlay holds or shadows and each base file its
    /// changes invalidate; a base record a hidden file declares is left out, and one
    /// declared in several files is read once, under the first. Base rows are borrowed
    /// from `base`.
    pub fn layered_records<'a>(
        &'a self,
        base: &'a Self,
        hidden: &'a dyn Fn(&SourceUnitId) -> bool,
    ) -> impl Iterator<Item = (RowLayer, &'a SymbolRecord)> {
        let records = base.records();
        let under = base.record_files();
        let filed = under.files.iter().flat_map(move |(unit, rows)| {
            rows.iter()
                .filter_map(|position| records.get(*position))
                .filter(move |record| base.record_units(record).min() == Some(unit))
        });
        let unfiled = under
            .unfiled
            .iter()
            .filter_map(|position| records.get(*position));
        let own = self
            .records()
            .iter()
            .map(|record| (RowLayer::Overlay, record));
        own.chain(
            filed
                .filter(move |record| base.record_visible(record, hidden))
                .chain(unfiled)
                .map(|record| (RowLayer::Base, record)),
        )
    }

    /// The record a provider-local reference names, read as an overlay over `base`: this
    /// graph's, else the base's unless a file `hidden` names declares it.
    #[must_use]
    pub fn layered_record_for<'a>(
        &'a self,
        base: &'a Self,
        hidden: &dyn Fn(&SourceUnitId) -> bool,
        reference: &ContributionReference,
    ) -> Option<(RowLayer, &'a SymbolRecord)> {
        if let Some(record) = self.record_for(reference) {
            return Some((RowLayer::Overlay, record));
        }
        base.record_for(reference)
            .filter(|record| base.record_visible(record, hidden))
            .map(|record| (RowLayer::Base, record))
    }

    /// Builds availability at one source position.
    #[must_use]
    pub fn scope_at(&self, unit: SourceUnitId, position: u64) -> Scope {
        let mut contributions = self
            .publications
            .publications()
            .flat_map(crate::ProviderPublication::rows)
            .filter(|contribution| {
                if !contribution
                    .applicability()
                    .applies_to(self.source_revision, self.tree_revision)
                {
                    return false;
                }
                contribution.source().map_or(
                    matches!(
                        contribution.applicability(),
                        SourceApplicability::Independent
                    ),
                    |binding| {
                        binding.unit() == &unit
                            && binding.range().start() <= position
                            && position < binding.range().end()
                    },
                )
            })
            .map(|contribution| contribution.key().clone())
            .collect::<Vec<_>>();
        contributions.sort();
        Scope {
            index_revision: self.index_revision,
            unit,
            position,
            contributions,
        }
    }
}

/// Deterministic Contribution normalizer.
#[derive(Debug, Default, Clone, Copy)]
pub struct Normalizer;

impl Normalizer {
    /// Normalizes captured publications for one index revision.
    ///
    /// Current identity anchors and declaration associations establish identity.
    /// Previous graph does not establish current owner or namespace.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when record construction detects invalid
    /// normalization output.
    pub fn normalize(
        index_revision: IndexRevision,
        source_revision: SourceRevision,
        tree_revision: TreeRevision,
        publications: &Arc<PublicationSet>,
        previous: Option<&NormalizedGraph>,
    ) -> Result<NormalizedGraph, RiftError> {
        let reason = if let Some(held) = previous {
            match admitted::rebuild(
                held,
                publications,
                index_revision,
                source_revision,
                tree_revision,
            )? {
                Ok(current) => return Ok(current),
                Err(reason) => reason,
            }
        } else {
            "first_publication"
        };
        let mut graph = Self::normalize_with(
            index_revision,
            source_revision,
            tree_revision,
            publications,
            &|_| None,
        )?;
        graph.group_work = (reason, 0);
        Ok(graph)
    }

    /// Normalizes edges with explicitly supplied, source-checked external targets.
    ///
    /// Existing local contributions take precedence, including unresolved local
    /// contributions. The callback cannot add records, anchors, or associations.
    ///
    /// # Errors
    /// Returns the same record validation errors as `normalize`.
    pub fn normalize_with(
        index_revision: IndexRevision,
        source_revision: SourceRevision,
        tree_revision: TreeRevision,
        publications: &Arc<PublicationSet>,
        external: &dyn Fn(&ContributionReference) -> Option<SymbolAddress>,
    ) -> Result<NormalizedGraph, RiftError> {
        let graph_publications = Arc::clone(publications);
        let contributions = applicable_contributions(publications, source_revision, tree_revision);
        let Associations {
            anchors,
            groups,
            conflicting,
            candidates,
        } = group_contributions(&contributions);

        build_graph(GraphBuild {
            index_revision,
            source_revision,
            tree_revision,
            publications: graph_publications,
            contributions: &contributions,
            anchors: &anchors,
            groups,
            conflicting: &conflicting,
            candidates,
            external,
        })
    }
}

struct Associations {
    anchors: Vec<BTreeSet<SymbolAddress>>,
    groups: UnionFind,
    conflicting: BTreeSet<usize>,
    candidates: Vec<AssociationCandidate>,
}

fn group_contributions(contributions: &[&Contribution]) -> Associations {
    let references = reference_index(contributions);
    let mut groups = UnionFind::new(contributions.len());
    let mut anchors = initial_anchors(contributions, &mut groups);
    let mut candidates = Vec::new();
    let edges = association_edges(contributions, &references, &mut candidates);
    union_compatible_edges(&mut groups, &edges, &anchors);
    anchors = component_anchors(&mut groups, &anchors);
    let conflicting = attach_unanchored_components(
        &mut groups,
        &edges,
        &anchors,
        contributions,
        &mut candidates,
    );

    Associations {
        anchors,
        groups,
        conflicting,
        candidates,
    }
}

fn initial_anchors(
    contributions: &[&Contribution],
    groups: &mut UnionFind,
) -> Vec<BTreeSet<SymbolAddress>> {
    let mut identities = BTreeMap::new();
    contributions
        .iter()
        .enumerate()
        .map(|(index, contribution)| {
            let mut anchors = BTreeSet::new();
            if let Some(identity) = contribution.identity_anchor() {
                if let Some(previous) =
                    identities.insert((identity, contribution.candidate_binding()), index)
                {
                    groups.union(previous, index);
                }
                anchors.insert(identity.clone());
            }
            anchors
        })
        .collect()
}

fn is_implementation(contribution: &Contribution) -> bool {
    contribution
        .facts()
        .is_some_and(|facts| facts.kind().0 == "impl_item")
}

fn applicable_contributions(
    publications: &PublicationSet,
    source_revision: SourceRevision,
    tree_revision: TreeRevision,
) -> Vec<&Contribution> {
    publications
        .publications()
        .flat_map(crate::ProviderPublication::rows)
        .filter(|contribution| {
            contribution
                .applicability()
                .applies_to(source_revision, tree_revision)
        })
        .collect()
}

fn reference_index(contributions: &[&Contribution]) -> BTreeMap<ContributionReference, usize> {
    contributions
        .iter()
        .enumerate()
        .map(|(index, contribution)| (contribution.key().reference().clone(), index))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BindingKey<'a> {
    unit: String,
    start: u64,
    end: u64,
    candidate_binding: Option<&'a rift_protocol::symbol_read::SymbolBinding>,
}

fn binding_key<'a>(
    binding: &rift_core::DeclarationBinding,
    candidate_binding: Option<&'a rift_protocol::symbol_read::SymbolBinding>,
) -> BindingKey<'a> {
    BindingKey {
        unit: binding.unit().to_string(),
        start: binding.range().start(),
        end: binding.range().end(),
        candidate_binding,
    }
}

fn association_edges(
    contributions: &[&Contribution],
    references: &BTreeMap<ContributionReference, usize>,
    candidates: &mut Vec<AssociationCandidate>,
) -> Vec<(usize, usize)> {
    let mut edges = BTreeSet::new();
    let mut by_binding = BTreeMap::<BindingKey, Vec<usize>>::new();
    for (index, contribution) in contributions.iter().enumerate() {
        if let Some(binding) = contribution.source() {
            by_binding
                .entry(binding_key(binding, contribution.candidate_binding()))
                .or_default()
                .push(index);
        }
    }
    for indexes in by_binding.values() {
        if let Some((&first, rest)) = indexes.split_first() {
            for &index in rest {
                edges.insert(ordered_edge(first, index));
            }
        }
    }

    for (index, contribution) in contributions.iter().enumerate() {
        for evidence in contribution.equivalence() {
            match evidence {
                EquivalenceEvidence::Declaration(binding) => {
                    if let Some(targets) =
                        by_binding.get(&binding_key(binding, contribution.candidate_binding()))
                    {
                        for &target in targets {
                            if index != target {
                                edges.insert(ordered_edge(index, target));
                            }
                        }
                    }
                }
                EquivalenceEvidence::Explicit(target) => match references.get(target) {
                    Some(&target_index)
                        if contribution.candidate_binding()
                            == contributions[target_index].candidate_binding() =>
                    {
                        edges.insert(ordered_edge(index, target_index));
                    }
                    Some(&target_index) => {
                        retain_conflict(index, target_index, contributions, candidates);
                    }
                    None => candidates.push(AssociationCandidate::new(
                        contribution.key().reference().clone(),
                        target.clone(),
                        AssociationState::TargetUnavailable,
                    )),
                },
                EquivalenceEvidence::Candidate(target) => {
                    candidates.push(AssociationCandidate::new(
                        contribution.key().reference().clone(),
                        target.clone(),
                        AssociationState::Candidate,
                    ));
                }
            }
        }
    }
    edges.into_iter().collect()
}

const fn ordered_edge(left: usize, right: usize) -> (usize, usize) {
    if left < right {
        (left, right)
    } else {
        (right, left)
    }
}

fn union_compatible_edges(
    groups: &mut UnionFind,
    edges: &[(usize, usize)],
    anchors: &[BTreeSet<SymbolAddress>],
) {
    for &(left, right) in edges {
        let left_anchors = &anchors[left];
        let right_anchors = &anchors[right];
        if (left_anchors.is_empty() && right_anchors.is_empty())
            || (!left_anchors.is_empty() && left_anchors == right_anchors)
        {
            groups.union(left, right);
        }
    }
}

fn component_anchors(
    groups: &mut UnionFind,
    anchors: &[BTreeSet<SymbolAddress>],
) -> Vec<BTreeSet<SymbolAddress>> {
    let mut combined = vec![BTreeSet::new(); anchors.len()];
    for (index, identities) in anchors.iter().enumerate() {
        let root = groups.find(index);
        combined[root].extend(identities.iter().cloned());
    }
    combined
}

fn attach_unanchored_components(
    groups: &mut UnionFind,
    edges: &[(usize, usize)],
    anchors: &[BTreeSet<SymbolAddress>],
    contributions: &[&Contribution],
    candidates: &mut Vec<AssociationCandidate>,
) -> BTreeSet<usize> {
    let mut neighbors = BTreeMap::<usize, BTreeMap<SymbolAddress, usize>>::new();
    for &(left, right) in edges {
        let left_root = groups.find(left);
        let right_root = groups.find(right);
        if left_root == right_root {
            continue;
        }
        let left_anchors = &anchors[left_root];
        let right_anchors = &anchors[right_root];
        match (left_anchors.len(), right_anchors.len()) {
            (0, 1) => {
                let identity = right_anchors.iter().next().expect("one anchor").clone();
                neighbors
                    .entry(left_root)
                    .or_default()
                    .insert(identity, right_root);
            }
            (1, 0) => {
                let identity = left_anchors.iter().next().expect("one anchor").clone();
                neighbors
                    .entry(right_root)
                    .or_default()
                    .insert(identity, left_root);
            }
            _ => {
                retain_conflict(left, right, contributions, candidates);
            }
        }
    }

    let mut conflicting = BTreeSet::new();
    for (root, targets) in neighbors {
        if targets.len() == 1 {
            let target = *targets.values().next().expect("one target");
            groups.union(root, target);
        } else {
            conflicting.insert(root);
            for &(left, right) in edges {
                let left_root = groups.find(left);
                let right_root = groups.find(right);
                if left_root == root || right_root == root {
                    retain_conflict(left, right, contributions, candidates);
                }
            }
        }
    }
    conflicting
}

fn retain_conflict(
    left: usize,
    right: usize,
    contributions: &[&Contribution],
    candidates: &mut Vec<AssociationCandidate>,
) {
    let candidate = AssociationCandidate::new(
        contributions[left].key().reference().clone(),
        contributions[right].key().reference().clone(),
        AssociationState::Conflicting,
    );
    if !candidates.contains(&candidate) {
        candidates.push(candidate);
    }
}

struct GraphBuild<'a> {
    index_revision: IndexRevision,
    source_revision: SourceRevision,
    tree_revision: TreeRevision,
    publications: Arc<PublicationSet>,
    contributions: &'a [&'a Contribution],
    anchors: &'a [BTreeSet<SymbolAddress>],
    groups: UnionFind,
    conflicting: &'a BTreeSet<usize>,
    candidates: Vec<AssociationCandidate>,
    external: &'a dyn Fn(&ContributionReference) -> Option<SymbolAddress>,
}

fn build_records(
    index_revision: IndexRevision,
    contributions: &[&Contribution],
    anchors: &[BTreeSet<SymbolAddress>],
    groups: &mut UnionFind,
    conflicting: &BTreeSet<usize>,
    mut ordinals: Option<&mut admitted::RecordOrdinals>,
) -> Result<(Vec<SymbolRecord>, BTreeMap<ContributionReference, usize>), RiftError> {
    let mut members = BTreeMap::<usize, Vec<usize>>::new();
    let mut count = 0;
    for index in 0..contributions.len() {
        let root = groups.find(index);
        count += usize::from(index == root);
        // A root's rank increases on its first union. A zero-rank root stands alone.
        if groups.rank[root] != 0 {
            members.entry(root).or_default().push(index);
        }
    }
    let mut records = Vec::with_capacity(count);
    let mut records_by_contribution = BTreeMap::new();
    for (root, &parent) in groups.parent.iter().enumerate() {
        if root != parent {
            continue;
        }
        let group = members.remove(&root);
        let indexes = group
            .as_deref()
            .unwrap_or_else(|| std::slice::from_ref(&root));
        let record = if let &[index] = indexes {
            let (identity, resolution) =
                record_identity(&anchors[index], conflicting.contains(&root));
            SymbolRecord::singleton(
                index_revision,
                identity,
                resolution,
                contributions[index].key().clone(),
            )?
        } else {
            let mut identities = BTreeSet::new();
            let mut keys = Vec::with_capacity(indexes.len());
            for &index in indexes {
                identities.extend(anchors[index].iter().cloned());
                keys.push(contributions[index].key().clone());
            }
            keys.sort();
            let (identity, resolution) = record_identity(&identities, conflicting.contains(&root));
            SymbolRecord::new(index_revision, identity, resolution, keys)?
        };
        let record_index = records.len();
        if let Some(ordinals) = ordinals.as_deref_mut() {
            ordinals.roots.push(root);
            for &index in indexes {
                ordinals.records[index] = record_index;
            }
        } else {
            for &index in indexes {
                records_by_contribution
                    .insert(contributions[index].key().reference().clone(), record_index);
            }
        }
        records.push(record);
    }
    Ok((records, records_by_contribution))
}

fn record_identity(
    anchors: &BTreeSet<SymbolAddress>,
    conflicting: bool,
) -> (Option<SymbolAddress>, SymbolResolution) {
    if conflicting || anchors.len() > 1 {
        (None, SymbolResolution::Conflicting)
    } else if let Some(identity) = anchors.first() {
        (Some(identity.clone()), SymbolResolution::Established)
    } else {
        (None, SymbolResolution::Unresolved)
    }
}

fn normalize_edges<'a, 'r>(
    index_revision: IndexRevision,
    contributions: impl IntoIterator<Item = &'a Contribution>,
    current_key: impl Fn(&Contribution) -> ContributionKey,
    identity_at: impl Fn(usize) -> Option<&'r SymbolAddress>,
    record_position: impl Fn(&ContributionReference) -> Option<usize>,
    external: &dyn Fn(&ContributionReference) -> Option<SymbolAddress>,
) -> (Vec<NormalizedReference>, Vec<NormalizedEdge>) {
    let normalize_target = |target: &ContributionReference| {
        let identity = if let Some(index) = record_position(target) {
            identity_at(index).cloned()
        } else {
            external(target)
        };
        identity.map_or_else(
            || NormalizedTarget::Contribution(target.clone()),
            NormalizedTarget::Symbol,
        )
    };
    let mut references = Vec::new();
    let mut edges = Vec::new();
    for contribution in contributions {
        references.extend(
            contribution
                .references()
                .iter()
                .map(|reference| NormalizedReference {
                    index_revision,
                    source: current_key(contribution),
                    binding: reference.source().clone(),
                    role: reference.role(),
                    targets: reference.targets().iter().map(&normalize_target).collect(),
                }),
        );
        edges.extend(contribution.edges().iter().map(|edge| NormalizedEdge {
            index_revision,
            source: current_key(contribution),
            kind: edge.kind(),
            target: normalize_target(edge.target()),
            derivation: edge.derivation(),
            occurrence: edge.occurrence().cloned(),
            target_source: edge.target_source().cloned().map(Box::new),
        }));
    }
    (references, edges)
}

fn sort_candidates(candidates: &mut [AssociationCandidate]) {
    candidates.sort_by(|left, right| {
        (
            left.source.provider(),
            left.source.symbol(),
            left.target.provider(),
            left.target.symbol(),
        )
            .cmp(&(
                right.source.provider(),
                right.source.symbol(),
                right.target.provider(),
                right.target.symbol(),
            ))
    });
}

fn build_graph(input: GraphBuild<'_>) -> Result<NormalizedGraph, RiftError> {
    let GraphBuild {
        index_revision,
        source_revision,
        tree_revision,
        publications,
        contributions,
        anchors,
        mut groups,
        conflicting,
        mut candidates,
        external,
    } = input;
    let mut ordinals =
        admitted::RecordOrdinals::for_publication(&publications, contributions.len());
    let (records, records_by_contribution) = build_records(
        index_revision,
        contributions,
        anchors,
        &mut groups,
        conflicting,
        ordinals.as_mut(),
    )?;
    sort_candidates(&mut candidates);
    let (references, edges) = normalize_edges(
        index_revision,
        contributions.iter().copied(),
        |row| row.key().clone(),
        |i| records.get(i).and_then(SymbolRecord::identity),
        |reference| match &ordinals {
            Some(ordinals) => ordinals.position(&publications, reference),
            None => records_by_contribution.get(reference).copied(),
        },
        external,
    );

    Ok(NormalizedGraph {
        index_revision,
        source_revision,
        tree_revision,
        publications,
        records: Records::dense(records),
        records_by_contribution,
        ordinals,
        group_work: ("full", 0),
        carried_membership: None,
        candidates,
        references,
        edges,
        reference_files: OnceLock::new(),
        edge_files: OnceLock::new(),
        candidate_files: OnceLock::new(),
        record_files: OnceLock::new(),
    })
}

#[derive(Debug)]
struct UnionFind {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl UnionFind {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
            rank: vec![0; len],
        }
    }

    fn find(&mut self, index: usize) -> usize {
        let parent = self.parent[index];
        if parent != index {
            self.parent[index] = self.find(parent);
        }
        self.parent[index]
    }

    fn union(&mut self, left: usize, right: usize) {
        let mut left_root = self.find(left);
        let mut right_root = self.find(right);
        if left_root == right_root {
            return;
        }
        if self.rank[left_root] < self.rank[right_root] {
            std::mem::swap(&mut left_root, &mut right_root);
        }
        self.parent[right_root] = left_root;
        if self.rank[left_root] == self.rank[right_root] {
            self.rank[left_root] = self.rank[left_root].saturating_add(1);
        }
    }
}

impl get_size2::GetSize for AssociationCandidate {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(
        &self,
        mut tracker: T,
    ) -> (usize, T) {
        let mut bytes: usize = 0;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.source, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.target, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        (bytes, tracker)
    }
}

impl get_size2::GetSize for NormalizedReference {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(
        &self,
        mut tracker: T,
    ) -> (usize, T) {
        let mut bytes: usize = 0;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.source, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.binding, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.targets, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        (bytes, tracker)
    }
}

impl get_size2::GetSize for NormalizedEdge {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(
        &self,
        mut tracker: T,
    ) -> (usize, T) {
        let mut bytes: usize = 0;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.source, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.target, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.occurrence, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (target_source, tracker) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.target_source, tracker);
        (bytes.saturating_add(target_source), tracker)
    }
}

impl get_size2::GetSize for NormalizedTarget {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        match self {
            Self::Symbol(value) => get_size2::GetSize::get_heap_size_with_tracker(value, tracker),
            Self::Contribution(value) => {
                get_size2::GetSize::get_heap_size_with_tracker(value, tracker)
            }
        }
    }
}

impl get_size2::GetSize for NormalizedGraph {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(
        &self,
        mut tracker: T,
    ) -> (usize, T) {
        let mut bytes = rift_protocol::btree_material_bytes::<ContributionReference, usize>(
            self.records_by_contribution.len(),
        )
        .saturating_add(2 * std::mem::size_of::<usize>());
        if let Some(ordinals) = &self.ordinals {
            bytes = bytes.saturating_add(ordinals.retained_bytes());
        }
        if let Some(membership) = &self.carried_membership {
            let (used, next) =
                get_size2::GetSize::get_heap_size_with_tracker(&membership.moved_units, tracker);
            bytes = bytes.saturating_add(used);
            tracker = next;
            let publication = &membership.publication;
            if publication.strong_count() == 0 && tracker.track(publication.as_ptr().cast::<()>()) {
                bytes = bytes.saturating_add(
                    std::mem::size_of::<PublicationSet>() + 2 * std::mem::size_of::<usize>(),
                );
            }
        }
        let (field, next) = rift_protocol::retained_arc_material(
            &self.publications,
            tracker,
            get_size2::GetSize::get_heap_size_with_tracker,
        );
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = self.records.retained(tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.records_by_contribution, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.candidates, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) =
            get_size2::GetSize::get_heap_size_with_tracker(&self.references, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        let (field, next) = get_size2::GetSize::get_heap_size_with_tracker(&self.edges, tracker);
        bytes = bytes.saturating_add(field);
        tracker = next;
        for files in [
            &self.reference_files,
            &self.edge_files,
            &self.candidate_files,
        ] {
            bytes = bytes.saturating_add(files.get().map_or(0, FileRuns::retained_bytes));
        }
        if let Some(records) = self.record_files.get() {
            let position = std::mem::size_of::<usize>();
            let files = rift_protocol::btree_material_bytes::<SourceUnitId, Vec<usize>>(
                records.files.len(),
            );
            bytes = records
                .files
                .values()
                .chain(std::iter::once(&records.unfiled))
                .fold(bytes.saturating_add(files), |bytes, rows| {
                    bytes.saturating_add(rows.capacity().saturating_mul(position))
                });
        }
        (bytes, tracker)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rift_core::{
        Contribution, ContributionEdge, ContributionKey, ContributionOrigin, ContributionReference,
        DeclarationBinding, EdgeKind, EquivalenceEvidence, ExactKind, IndexRevision, Language,
        PortableSymbolFacts, ProviderId, ProviderRevision, ProviderSymbolId, ReferenceRole,
        SemanticReference, SourceApplicability, SourceKind, SourceLocation, SourceRange,
        SourceResolverId, SourceRevision, SourceUnitId, SymbolResolution, TreeRevision,
    };
    use rift_protocol::identity::SymbolAddress;

    use super::{AssociationState, NormalizedGraph, Normalizer};
    use crate::{ProviderPublication, PublicationSet};

    fn provider(value: &str) -> ProviderId {
        ProviderId::new(value).expect("provider")
    }

    fn provider_revision(value: u64) -> ProviderRevision {
        ProviderRevision::new(value).expect("provider revision")
    }

    fn source_revision(value: u64) -> SourceRevision {
        SourceRevision::new(value).expect("source revision")
    }

    fn tree_revision(value: u64) -> TreeRevision {
        TreeRevision::new(value).expect("tree revision")
    }

    fn index_revision(value: u64) -> IndexRevision {
        IndexRevision::new(value).expect("index revision")
    }

    fn source_unit(path: &str) -> SourceUnitId {
        SourceUnitId::new(
            SourceResolverId::new("project").expect("resolver"),
            rift_core::SourcePath::new(path).expect("source path"),
        )
        .expect("source unit")
    }

    fn binding(path: &str, start: u64) -> DeclarationBinding {
        DeclarationBinding::new(
            source_unit(path),
            SourceRange::new(start, start + 8).expect("range"),
        )
    }

    fn facts(name: &str) -> PortableSymbolFacts {
        PortableSymbolFacts::new(
            Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            name,
            name,
            ExactKind("struct".to_owned()),
        )
    }

    fn reference(provider_id: &str, symbol: &str) -> ContributionReference {
        ContributionReference::new(
            provider(provider_id),
            ProviderSymbolId::new(symbol).expect("provider symbol"),
        )
    }

    struct ContributionInput<'a> {
        provider: &'a str,
        publication: u64,
        symbol: &'a str,
        applicability: SourceApplicability,
        source: Option<DeclarationBinding>,
        identity: Option<&'a str>,
        equivalence: Vec<EquivalenceEvidence>,
    }

    fn contribution(input: ContributionInput<'_>) -> Contribution {
        let origin = if input.source.is_some() {
            ContributionOrigin::new(
                Some(SourceLocation::Project { package: None }),
                SourceKind::Authored,
            )
            .expect("authored origin")
        } else {
            ContributionOrigin::new(None, SourceKind::Synthetic).expect("synthetic origin")
        };
        let mut builder = Contribution::builder(
            ContributionKey::new(
                provider(input.provider),
                provider_revision(input.publication),
                ProviderSymbolId::new(input.symbol).expect("provider symbol"),
            ),
            input.applicability,
            facts(input.symbol),
            origin,
        )
        .equivalence(input.equivalence);
        if let Some(source) = input.source {
            builder = builder.source(source);
        }
        if let Some(identity) = input.identity {
            builder = builder.identity_anchor(SymbolAddress::parse(identity).expect("symbol FQDN"));
        }
        builder.build().expect("Contribution")
    }

    fn exact(
        provider_id: &str,
        publication: u64,
        symbol: &str,
        tree: u64,
        source: DeclarationBinding,
        identity: Option<&str>,
        equivalence: Vec<EquivalenceEvidence>,
    ) -> Contribution {
        contribution(ContributionInput {
            provider: provider_id,
            publication,
            symbol,
            applicability: SourceApplicability::Exact {
                source_revision: source_revision(1),
                tree_revision: tree_revision(tree),
            },
            source: Some(source),
            identity,
            equivalence,
        })
    }

    fn independent(
        provider_id: &str,
        publication: u64,
        symbol: &str,
        equivalence: Vec<EquivalenceEvidence>,
    ) -> Contribution {
        contribution(ContributionInput {
            provider: provider_id,
            publication,
            symbol,
            applicability: SourceApplicability::Independent,
            source: None,
            identity: None,
            equivalence,
        })
    }

    fn publication(
        provider_id: &str,
        revision: u64,
        contributions: Vec<Contribution>,
    ) -> ProviderPublication {
        ProviderPublication::new(
            provider(provider_id),
            provider_revision(revision),
            contributions,
        )
        .expect("publication")
    }

    fn publications(values: Vec<ProviderPublication>) -> Arc<PublicationSet> {
        let mut set = PublicationSet::empty();
        for publication in values {
            set = set.replaced(publication);
        }
        Arc::new(set)
    }

    fn normalize(
        publications: &Arc<PublicationSet>,
        tree: u64,
        previous: Option<&NormalizedGraph>,
    ) -> NormalizedGraph {
        Normalizer::normalize(
            index_revision(tree),
            source_revision(1),
            tree_revision(tree),
            publications,
            previous,
        )
        .expect("normalized graph")
    }

    fn check_admitted(
        set: &Arc<PublicationSet>,
        revision: u64,
        previous: &NormalizedGraph,
        eligible: bool,
    ) -> NormalizedGraph {
        let reused = super::admitted::rebuild(
            previous,
            set,
            index_revision(revision),
            source_revision(1),
            tree_revision(revision),
        )
        .expect("valid normalization");
        assert_eq!(reused.is_ok(), eligible);
        let warm = normalize(set, revision, Some(previous));
        let cold = normalize(set, revision, None);
        assert_eq!(warm.records(), cold.records());
        assert_eq!(warm.candidates(), cold.candidates());
        assert_eq!(warm.references(), cold.references());
        assert_eq!(warm.edges(), cold.edges());
        for row in set
            .publications()
            .flat_map(ProviderPublication::contributions)
        {
            let key = row.key();
            assert_eq!(
                warm.record_position_for(key.reference()),
                cold.record_position_for(key.reference())
            );
            assert_eq!(warm.contribution(key), cold.contribution(key));
        }
        warm
    }

    fn moving_publication(
        revision: u64,
        marker: Option<(&str, u64)>,
        split: bool,
    ) -> Arc<PublicationSet> {
        let start = 10 * revision;
        let row = |symbol, offset, anchor| {
            exact(
                "syntax",
                revision,
                symbol,
                revision,
                binding("main.ts", offset),
                anchor,
                vec![],
            )
        };
        let caller = row("caller", start, None);
        let caller = Contribution::builder(
            caller.key().clone(),
            caller.applicability(),
            caller.facts().expect("facts").clone(),
            caller.origin().clone(),
        )
        .source(caller.source().expect("binding").clone())
        .edges(vec![ContributionEdge::new(
            EdgeKind::Alias,
            reference("syntax", "marker"),
        )])
        .build()
        .expect("caller");
        let mut rows = vec![caller, row("overlap", start + u64::from(split), None)];
        if let Some((identity, offset)) = marker {
            rows.push(row("marker", offset, Some(identity)));
        }
        rows.push(row(
            "retained",
            100,
            Some("rift://symbol/rust/app#Retained"),
        ));
        publications(vec![publication("syntax", revision, rows)])
    }

    #[test]
    fn carried_record_point_reads_keep_current_keys_without_materializing_the_slice() {
        let root = normalize(&moving_publication(1, None, false), 1, None);
        let changed = |revision| {
            moving_publication(
                revision,
                Some(("rift://symbol/rust/app#Marker", 150)),
                false,
            )
        };
        let first = normalize(&changed(2), 2, Some(&root));
        assert!(first.records.borrowed_layout());
        let next = normalize(&changed(3), 3, Some(&first));
        let fresh = normalize(&changed(3), 3, None);
        assert!(next.records.borrowed_layout());
        assert!(get_size2::GetSize::get_heap_size(&next) > 0);
        assert!(next.records.borrowed_layout());
        assert_eq!(next.record_count(), fresh.record_count());
        for (i, expected) in fresh.records().iter().enumerate() {
            let current = next.record_at(i).expect("present current record");
            assert_eq!(current.as_ref(), expected);
            assert_eq!(
                next.record_assembles_facts(i),
                crate::SymbolAssembler::assembles_facts(&fresh, expected)
            );
            assert_eq!(
                next.record_state(i),
                Some((expected.resolution(), expected.identity()))
            );
            assert!(
                current
                    .contributions()
                    .iter()
                    .all(|key| key.publication() == provider_revision(3))
            );
            assert!(
                next.record_contributions(i)
                    .eq(fresh.record_contributions(i))
            );
        }
        assert!(!next.record_assembles_facts(next.record_count()));
        assert!(next.record_at(next.record_count()).is_none());
        assert!(next.record_state(next.record_count()).is_none());
        assert!(next.records.borrowed_layout());
        assert!(first.records.borrowed_layout());
        let marker = reference("syntax", "marker");
        assert!(next.identity_for(&marker).is_some());
        assert!(next.records.borrowed_layout());
        std::thread::scope(|scope| {
            let left = scope.spawn(|| next.records());
            let right = scope.spawn(|| next.records());
            assert!(std::ptr::eq(
                left.join().expect("first read"),
                right.join().expect("second read")
            ));
        });
        assert_eq!(next.records(), fresh.records());
        let position = next.record_position_for(&marker).expect("marker position");
        assert!(std::ptr::eq(
            next.records()
                .get(position)
                .expect("current record position"),
            next.record_for(&marker).expect("marker record")
        ));
        assert!(first.records.borrowed_layout());
        let restored = normalize(&moving_publication(4, None, false), 4, Some(&next));
        assert!(restored.records.borrowed_layout());
        assert!(restored.record_position_for(&marker).is_none());
        assert_eq!(
            restored.records(),
            normalize(&moving_publication(4, None, false), 4, None).records()
        );
    }

    #[test]
    fn admitted_range_moves_and_singular_insert_wake_a_missing_alias_until_restoration() {
        let first = normalize(&moving_publication(1, None, false), 1, None);
        let target = || reference("syntax", "marker");
        assert!(first.record_for(&target()).is_none());
        let with_marker =
            moving_publication(2, Some(("rift://symbol/rust/app#Marker", 150)), false);
        let second = check_admitted(&with_marker, 2, &first, true);
        assert!(second.identity_for(&target()).is_some());
        assert_ne!(first.edges()[0].target(), second.edges()[0].target());
        let third = check_admitted(&moving_publication(3, None, false), 3, &second, true);
        assert_eq!(third.edges()[0].target(), first.edges()[0].target());
        assert!(second.identity_for(&target()).is_some());
        assert!(first.record_for(&target()).is_none());
    }

    #[test]
    fn changed_equality_classes_claimant_collisions_and_additional_providers_rebuild() {
        let first = normalize(&moving_publication(1, None, false), 1, None);
        for changed in [
            moving_publication(2, None, true),
            moving_publication(2, Some(("rift://symbol/rust/app#Retained", 150)), false),
            moving_publication(2, Some(("rift://symbol/rust/app#Marker", 20)), false),
            Arc::new(moving_publication(2, None, false).replaced(publication(
                "external",
                2,
                vec![independent("external", 2, "imported", vec![])],
            ))),
        ] {
            check_admitted(&changed, 2, &first, false);
        }
    }

    #[test]
    fn physical_bindings_do_not_establish_an_unproved_logical_identity() {
        let set = publications(vec![publication(
            "syntax",
            1,
            vec![exact(
                "syntax",
                1,
                "Beacon",
                1,
                binding("src/lib.rs", 0),
                None,
                vec![],
            )],
        )]);
        let graph = normalize(&set, 1, None);
        let record = graph
            .record_for(&reference("syntax", "Beacon"))
            .expect("retained record");
        assert_eq!(record.resolution(), SymbolResolution::Unresolved);
        assert!(record.identity().is_none());
        let held = graph
            .contribution(&record.contributions()[0])
            .expect("retained facts");
        assert_eq!(held.facts().expect("symbol facts").name(), "Beacon");
        assert_eq!(
            held.source().expect("physical source").unit(),
            &source_unit("src/lib.rs")
        );
        let next = normalize(&set, 2, Some(&graph));
        assert!(next.identity_for(&reference("syntax", "Beacon")).is_none());
    }

    #[test]
    fn test_source_less_anchors_keep_distinct_owners_and_unresolved_facts() {
        let package = "rift://symbol/rust/tokio#Beacon";
        let runtime = "rift://symbol/rust/core#Beacon";
        let anchored = |provider, identity| {
            contribution(ContributionInput {
                provider,
                publication: 1,
                symbol: "Beacon",
                applicability: SourceApplicability::Independent,
                source: None,
                identity: Some(identity),
                equivalence: Vec::new(),
            })
        };
        let set = publications(vec![
            publication("lsp", 1, vec![anchored("lsp", package)]),
            publication("syntax", 1, vec![anchored("syntax", runtime)]),
            publication(
                "docs",
                1,
                vec![independent("docs", 1, "Beacon", Vec::new())],
            ),
        ]);
        let graph = normalize(&set, 1, None);
        assert_eq!(graph.records().len(), 3);
        for (provider, identity) in [("lsp", package), ("syntax", runtime)] {
            let record = graph
                .record_for(&reference(provider, "Beacon"))
                .expect("record");
            assert_eq!(record.resolution(), SymbolResolution::Established);
            assert_eq!(record.identity().map(SymbolAddress::as_str), Some(identity));
            let assembled =
                crate::SymbolAssembler::assemble(&graph, record, &[]).expect("assembly");
            assert_eq!(
                assembled.identity().map(SymbolAddress::as_str),
                Some(identity)
            );
            assert_eq!(assembled.facts().expect("facts").name(), "Beacon");
            assert_eq!(assembled.origin().source_kind(), SourceKind::Synthetic);
            assert!(assembled.origin().location().is_none());
            for key in assembled.contributions() {
                assert!(
                    graph
                        .contribution(key)
                        .expect("contribution")
                        .source()
                        .is_none()
                );
            }
        }
        let unresolved = graph
            .record_for(&reference("docs", "Beacon"))
            .expect("unresolved record");
        assert_eq!(unresolved.resolution(), SymbolResolution::Unresolved);
        assert!(unresolved.identity().is_none());
        let next = normalize(&set, 2, Some(&graph));
        for provider in ["lsp", "syntax"] {
            assert_eq!(
                next.identity_for(&reference(provider, "Beacon")),
                graph.identity_for(&reference(provider, "Beacon"))
            );
        }
    }

    /// Every published contribution resolves through the position index by
    /// its own exact key, and a key the set never published answers `None`
    /// instead of a neighbor at the same position.
    #[test]
    fn contribution_lookup_answers_each_published_key_and_refuses_foreign_ones() {
        let set = publications(vec![
            publication(
                "syntax",
                1,
                vec![
                    exact(
                        "syntax",
                        1,
                        "one",
                        1,
                        binding("src/lib.rs", 0),
                        None,
                        vec![],
                    ),
                    exact(
                        "syntax",
                        1,
                        "two",
                        2,
                        binding("src/lib.rs", 8),
                        None,
                        vec![],
                    ),
                ],
            ),
            publication(
                "native",
                1,
                vec![exact(
                    "native",
                    1,
                    "one",
                    1,
                    binding("src/lib.rs", 0),
                    None,
                    vec![],
                )],
            ),
        ]);
        let graph = normalize(&set, 1, None);
        for provider_publication in set.publications() {
            for contribution in provider_publication.contributions() {
                let answered = graph
                    .contribution(contribution.key())
                    .expect("every published key resolves");
                assert!(
                    std::ptr::eq(answered, contribution),
                    "the lookup answers from the provider publication that admitted the key"
                );
            }
        }
        let old = ContributionKey::new(
            provider("syntax"),
            provider_revision(1),
            ProviderSymbolId::new("one").expect("provider symbol"),
        );
        let new = independent("syntax", 2, "one", vec![]);
        let new_key = new.key().clone();
        let missing = independent("syntax", 1, "missing", vec![]);
        let other = independent("other", 1, "one", vec![]);
        for key in [&new_key, missing.key(), other.key()] {
            assert!(graph.contribution(key).is_none());
        }

        let next_set = Arc::new(set.replaced(publication("syntax", 2, vec![new])));
        let next = normalize(&next_set, 1, Some(&graph));
        assert!(next.contribution(&old).is_none());
        assert!(next.contribution(&new_key).is_some());
        assert!(graph.contribution(&old).is_some());
        assert!(graph.contribution(&new_key).is_none());
    }

    #[test]
    fn applicability_excludes_another_tree_and_keeps_independent_facts() {
        let set = publications(vec![publication(
            "syntax",
            1,
            vec![
                exact(
                    "syntax",
                    1,
                    "one",
                    1,
                    binding("src/lib.rs", 0),
                    None,
                    vec![],
                ),
                exact(
                    "syntax",
                    1,
                    "two",
                    2,
                    binding("src/lib.rs", 8),
                    None,
                    vec![],
                ),
                independent("syntax", 1, "guide", vec![]),
            ],
        )]);
        let graph = normalize(&set, 1, None);
        assert_eq!(graph.records().len(), 2);
        assert!(graph.record_for(&reference("syntax", "one")).is_some());
        assert!(graph.record_for(&reference("syntax", "two")).is_none());
        let captured = &set
            .provider(&provider("syntax"))
            .expect("syntax")
            .contributions()[1];
        assert!(std::ptr::eq(
            graph.contribution(captured.key()).expect("captured row"),
            captured
        ));
        assert!(graph.record_for(&reference("syntax", "guide")).is_some());
    }

    #[test]
    fn shared_declaration_binding_joins_provider_facts() {
        let declaration = binding("src/lib.rs", 0);
        let identity = "rift://symbol/rust/app#Beacon";
        let set = publications(vec![
            publication(
                "syntax",
                1,
                vec![exact(
                    "syntax",
                    1,
                    "Beacon",
                    1,
                    declaration.clone(),
                    Some(identity),
                    vec![],
                )],
            ),
            publication(
                "native",
                1,
                vec![exact("native", 1, "Beacon", 1, declaration, None, vec![])],
            ),
        ]);
        let graph = normalize(&set, 1, None);
        assert_eq!(graph.records().len(), 1);
        let record = &graph.records()[0];
        assert_eq!(record.identity().map(SymbolAddress::as_str), Some(identity));
        assert_eq!(record.contributions().len(), 2);
    }

    #[test]
    fn explicit_equivalence_attaches_revision_independent_facts() {
        let target = reference("syntax", "Beacon");
        let set = publications(vec![
            publication(
                "syntax",
                1,
                vec![exact(
                    "syntax",
                    1,
                    "Beacon",
                    1,
                    binding("src/lib.rs", 0),
                    Some("rift://symbol/rust/app#Beacon"),
                    vec![],
                )],
            ),
            publication(
                "docs",
                1,
                vec![independent(
                    "docs",
                    1,
                    "Beacon",
                    vec![EquivalenceEvidence::Explicit(target)],
                )],
            ),
        ]);
        let graph = normalize(&set, 1, None);
        assert_eq!(graph.records().len(), 1);
        assert_eq!(graph.records()[0].contributions().len(), 2);
    }

    #[test]
    fn layered_records_and_candidates_skip_exactly_the_shadowed_file() {
        use super::RowLayer;

        let syntax = |symbol: &str, path: &str| {
            exact("syntax", 1, symbol, 1, binding(path, 0), None, vec![])
        };
        let native = |symbol: &str, path: &str, target: &str| {
            let evidence = vec![EquivalenceEvidence::Candidate(reference("syntax", target))];
            exact("native", 1, symbol, 1, binding(path, 16), None, evidence)
        };
        let base = normalize(
            &publications(vec![
                publication(
                    "syntax",
                    1,
                    vec![
                        syntax("Alpha", "src/a.rs"),
                        syntax("Beta", "src/b.rs"),
                        syntax("Gamma", "src/c.rs"),
                    ],
                ),
                publication(
                    "native",
                    1,
                    vec![
                        native("One", "src/a.rs", "Gamma"),
                        native("Two", "src/c.rs", "Beta"),
                    ],
                ),
                publication("docs", 1, vec![independent("docs", 1, "guide", vec![])]),
            ]),
            1,
            None,
        );
        let overlay = normalize(
            &publications(vec![publication(
                "syntax",
                1,
                vec![syntax("Delta", "src/b.rs")],
            )]),
            1,
            None,
        );
        let (a, b, c) = (
            source_unit("src/a.rs"),
            source_unit("src/b.rs"),
            source_unit("src/c.rs"),
        );
        let symbol = |record: &rift_core::SymbolRecord| {
            record.contributions()[0]
                .reference()
                .symbol()
                .as_str()
                .to_owned()
        };

        assert_eq!(base.records().len(), 6);
        let of = |unit| base.file_records(unit).map(symbol).collect::<Vec<_>>();
        let (in_a, in_b, in_c) = (of(&a), of(&b), of(&c));
        assert_eq!(in_a.len(), 2);
        assert_eq!(in_b, ["Beta"]);
        assert_eq!(in_c.len(), 2);
        assert_eq!(base.candidates().len(), 2);
        assert_eq!(base.file_candidates(&a).count(), 1);
        assert_eq!(base.file_candidates(&c).count(), 1);
        assert_eq!(base.file_candidates(&b).count(), 0);

        let hidden = |unit: &SourceUnitId| *unit == b;
        let records = overlay
            .layered_records(&base, &hidden)
            .map(|(layer, record)| (layer, symbol(record)))
            .collect::<Vec<_>>();
        let mut expected = vec![(RowLayer::Overlay, "Delta".to_owned())];
        expected.extend(
            in_a.into_iter()
                .chain(in_c)
                .map(|name| (RowLayer::Base, name)),
        );
        expected.push((RowLayer::Base, "guide".to_owned()));
        assert_eq!(records, expected);

        // The candidate stated in `a` stays; the one whose target `b` declared goes with it.
        let candidates = overlay
            .layered_candidates(&base, &hidden)
            .map(|(layer, candidate)| (layer, candidate.source().symbol().as_str().to_owned()))
            .collect::<Vec<_>>();
        assert_eq!(candidates, [(RowLayer::Base, "One".to_owned())]);

        let found = |name: &str| {
            overlay
                .layered_record_for(&base, &hidden, &reference("syntax", name))
                .map(|(layer, _)| layer)
        };
        assert_eq!(found("Delta"), Some(RowLayer::Overlay));
        assert_eq!(found("Alpha"), Some(RowLayer::Base));
        assert_eq!(found("Beta"), None);
    }

    #[test]
    fn candidate_evidence_never_establishes_identity() {
        let target = reference("syntax", "Beacon");
        let set = publications(vec![
            publication(
                "syntax",
                1,
                vec![independent("syntax", 1, "Beacon", vec![])],
            ),
            publication(
                "docs",
                1,
                vec![independent(
                    "docs",
                    1,
                    "Beacon",
                    vec![EquivalenceEvidence::Candidate(target)],
                )],
            ),
        ]);
        let graph = normalize(&set, 1, None);
        assert_eq!(graph.records().len(), 2);
        assert!(
            graph
                .records()
                .iter()
                .all(|record| { record.resolution() == SymbolResolution::Unresolved })
        );
        assert_eq!(graph.candidates().len(), 1);
        assert_eq!(graph.candidates()[0].state(), AssociationState::Candidate);
    }

    #[test]
    fn conflicting_anchors_remain_separate_records() {
        let syntax = reference("syntax", "Beacon");
        let set = publications(vec![
            publication(
                "syntax",
                1,
                vec![exact(
                    "syntax",
                    1,
                    "Beacon",
                    1,
                    binding("src/lib.rs", 0),
                    Some("rift://symbol/rust/app#Beacon"),
                    vec![],
                )],
            ),
            publication(
                "native",
                1,
                vec![exact(
                    "native",
                    1,
                    "Other",
                    1,
                    binding("src/other.rs", 0),
                    Some("rift://symbol/rust/other#Other"),
                    vec![EquivalenceEvidence::Explicit(syntax)],
                )],
            ),
        ]);
        let graph = normalize(&set, 1, None);
        assert_eq!(graph.records().len(), 2);
        assert!(
            graph
                .records()
                .iter()
                .all(|record| { record.resolution() == SymbolResolution::Established })
        );
        assert_eq!(graph.candidates().len(), 1);
        assert_eq!(graph.candidates()[0].state(), AssociationState::Conflicting);
    }

    fn assert_explicit_anchor_replacement(previous_identity: &str, current_identity: &str) {
        let anchored = |revision, identity| {
            contribution(ContributionInput {
                provider: "syntax",
                publication: revision,
                symbol: "Beacon",
                applicability: SourceApplicability::Independent,
                source: None,
                identity: Some(identity),
                equivalence: Vec::new(),
            })
        };
        let first_set = publications(vec![publication(
            "syntax",
            1,
            vec![anchored(1, previous_identity)],
        )]);
        let first = normalize(&first_set, 1, None);
        let second_set = publications(vec![publication(
            "syntax",
            2,
            vec![anchored(2, current_identity)],
        )]);
        let second = normalize(&second_set, 2, Some(&first));
        let reference = reference("syntax", "Beacon");
        let current = second.record_for(&reference).expect("current record");
        assert_eq!(second.records().len(), 1);
        assert_eq!(current.resolution(), SymbolResolution::Established);
        assert_eq!(
            current.identity().map(SymbolAddress::as_str),
            Some(current_identity)
        );
        assert!(second.candidates().is_empty());
        assert_eq!(first.records().len(), 1);
        assert_eq!(
            first
                .record_for(&reference)
                .expect("previous record")
                .resolution(),
            SymbolResolution::Established,
        );
        assert_eq!(
            first.identity_for(&reference).map(SymbolAddress::as_str),
            Some(previous_identity)
        );
    }

    #[test]
    fn explicit_owner_anchor_replaces_previous_provider_local_identity() {
        assert_explicit_anchor_replacement(
            "rift://symbol/rust/tokio#Beacon",
            "rift://symbol/rust/tokio#Beacon",
        );
    }

    #[test]
    fn explicit_namespace_anchor_replaces_previous_provider_local_identity() {
        assert_explicit_anchor_replacement(
            "rift://symbol/rust/tokio/old_module#Beacon",
            "rift://symbol/rust/tokio/new_module#Beacon",
        );
    }

    #[test]
    fn competing_canonical_anchors_remain_distinct_despite_explicit_equivalence() {
        let first_identity = "rift://symbol/rust/tokio#Beacon";
        let other_identity = "rift://symbol/rust/tokio#Other";
        let first = contribution(ContributionInput {
            provider: "syntax",
            publication: 1,
            symbol: "Beacon",
            applicability: SourceApplicability::Independent,
            source: None,
            identity: Some(first_identity),
            equivalence: Vec::new(),
        });
        let other = contribution(ContributionInput {
            provider: "native",
            publication: 1,
            symbol: "Other",
            applicability: SourceApplicability::Independent,
            source: None,
            identity: Some(other_identity),
            equivalence: vec![EquivalenceEvidence::Explicit(reference("syntax", "Beacon"))],
        });
        let set = publications(vec![
            publication("syntax", 1, vec![first]),
            publication("native", 1, vec![other]),
        ]);
        let graph = normalize(&set, 1, None);
        assert_eq!(graph.records().len(), 2);
        for (provider, symbol, identity) in [
            ("syntax", "Beacon", first_identity),
            ("native", "Other", other_identity),
        ] {
            let record = graph
                .record_for(&reference(provider, symbol))
                .expect("record");
            assert_eq!(record.resolution(), SymbolResolution::Established);
            assert_eq!(record.identity().map(SymbolAddress::as_str), Some(identity));
        }
        assert_eq!(graph.candidates().len(), 1);
        assert_eq!(graph.candidates()[0].state(), AssociationState::Conflicting);
    }

    #[test]
    fn equal_canonical_anchors_join_independent_provider_contributions() {
        let identity = "rift://symbol/rust/tokio#Beacon";
        let anchored = |provider| {
            contribution(ContributionInput {
                provider,
                publication: 1,
                symbol: "Beacon",
                applicability: SourceApplicability::Independent,
                source: None,
                identity: Some(identity),
                equivalence: Vec::new(),
            })
        };
        let set = publications(vec![
            publication("syntax", 1, vec![anchored("syntax")]),
            publication("native", 1, vec![anchored("native")]),
        ]);
        let graph = normalize(&set, 1, None);
        assert_eq!(graph.records().len(), 1);
        let record = &graph.records()[0];
        assert_eq!(record.resolution(), SymbolResolution::Established);
        assert_eq!(record.identity().map(SymbolAddress::as_str), Some(identity));
        assert_eq!(record.contributions().len(), 2);
        for provider in ["syntax", "native"] {
            assert_eq!(
                graph.identity_for(&reference(provider, "Beacon")),
                Some(record.identity().expect("identity"))
            );
        }
        assert!(graph.candidates().is_empty());
    }

    #[test]
    fn canonical_anchor_union_preserves_record_and_member_order() {
        let shared = "rift://symbol/rust/app#Shared";
        let distinct = "rift://symbol/rust/app#Distinct";
        let rows = [
            ("z-first", Some(shared)),
            ("intervening", Some(distinct)),
            ("a-later", Some(shared)),
            ("unresolved", None),
            ("m-last", Some(shared)),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (symbol, identity))| {
            exact(
                "syntax",
                1,
                symbol,
                1,
                binding(
                    "src/lib.rs",
                    u64::try_from(index).expect("fixture index") * 16,
                ),
                identity,
                vec![],
            )
        })
        .collect();
        let set = publications(vec![publication("syntax", 1, rows)]);
        let graph = normalize(&set, 1, None);
        assert_eq!(graph.records().len(), 3);
        let combined = &graph.records()[0];
        assert_eq!(combined.identity().map(SymbolAddress::as_str), Some(shared));
        let members = combined
            .contributions()
            .iter()
            .map(|key| key.reference().symbol().as_str())
            .collect::<Vec<_>>();
        assert_eq!(members, ["a-later", "m-last", "z-first"]);
        assert_eq!(
            graph.records()[1].identity().map(SymbolAddress::as_str),
            Some(distinct)
        );
        assert_eq!(
            graph.records()[2].resolution(),
            SymbolResolution::Unresolved
        );
        for symbol in ["z-first", "a-later", "m-last"] {
            assert_eq!(
                graph.record_position_for(&reference("syntax", symbol)),
                Some(0)
            );
        }
        assert!(graph.candidates().is_empty());
    }

    #[test]
    fn missing_current_namespace_does_not_inherit_a_previous_anchor() {
        for current_path in ["src/lib.rs", "src/moved.rs"] {
            let previous_identity = "rift://symbol/rust/app#Beacon";
            let first_set = publications(vec![publication(
                "syntax",
                1,
                vec![exact(
                    "syntax",
                    1,
                    "Beacon",
                    1,
                    binding("src/lib.rs", 0),
                    Some(previous_identity),
                    vec![],
                )],
            )]);
            let first = normalize(&first_set, 1, None);
            let second_set = publications(vec![publication(
                "syntax",
                2,
                vec![exact(
                    "syntax",
                    2,
                    "Beacon",
                    2,
                    binding(current_path, 0),
                    None,
                    vec![],
                )],
            )]);
            let second = normalize(&second_set, 2, Some(&first));
            let reference = reference("syntax", "Beacon");
            let current = second.record_for(&reference).expect("current record");
            assert_eq!(current.resolution(), SymbolResolution::Unresolved);
            assert!(current.identity().is_none());
            let held = second
                .contribution(&current.contributions()[0])
                .expect("current facts");
            assert_eq!(held.facts().expect("symbol facts").name(), "Beacon");
            assert_eq!(
                held.source().expect("physical source").unit(),
                &source_unit(current_path)
            );
            assert_eq!(
                first.identity_for(&reference).map(SymbolAddress::as_str),
                Some(previous_identity)
            );
            assert_eq!(
                first
                    .record_for(&reference)
                    .expect("previous record")
                    .resolution(),
                SymbolResolution::Established
            );
        }
    }

    #[test]
    fn provider_local_continuity_retains_identity_across_publications() {
        let first_set = publications(vec![publication(
            "syntax",
            1,
            vec![exact(
                "syntax",
                1,
                "Beacon",
                1,
                binding("src/lib.rs", 0),
                Some("rift://symbol/rust/app#Beacon"),
                vec![],
            )],
        )]);
        let first = normalize(&first_set, 1, None);
        let second_set = publications(vec![publication(
            "syntax",
            2,
            vec![exact(
                "syntax",
                2,
                "Beacon",
                2,
                binding("src/lib.rs", 0),
                Some("rift://symbol/rust/app#Beacon"),
                vec![],
            )],
        )]);
        let second = normalize(&second_set, 2, Some(&first));
        assert_eq!(
            second
                .record_for(&reference("syntax", "Beacon"))
                .and_then(rift_core::SymbolRecord::identity)
                .map(SymbolAddress::as_str),
            Some("rift://symbol/rust/app#Beacon")
        );
    }

    #[test]
    fn references_edges_and_scope_keep_resolution_state() {
        let target = reference("syntax", "Beacon");
        let syntax = exact(
            "syntax",
            1,
            "Beacon",
            1,
            binding("src/lib.rs", 0),
            Some("rift://symbol/rust/app#Beacon"),
            vec![],
        );
        let semantic_base = exact(
            "native",
            1,
            "caller",
            1,
            binding("src/lib.rs", 16),
            None,
            vec![],
        );
        let semantic = Contribution::builder(
            semantic_base.key().clone(),
            semantic_base.applicability(),
            semantic_base.facts().expect("portable facts").clone(),
            semantic_base.origin().clone(),
        )
        .source(semantic_base.source().expect("source").clone())
        .references(vec![
            SemanticReference::new(
                binding("src/lib.rs", 24),
                ReferenceRole::Read,
                vec![target.clone()],
            )
            .expect("reference"),
        ])
        .edges(vec![
            ContributionEdge::new(EdgeKind::Reference, target),
            ContributionEdge::new(EdgeKind::Implementation, reference("missing", "Trait")),
        ])
        .build()
        .expect("semantic contribution");
        let set = publications(vec![
            publication("syntax", 1, vec![syntax]),
            publication("native", 1, vec![semantic]),
            publication("docs", 1, vec![independent("docs", 1, "guide", vec![])]),
        ]);
        let graph = normalize(&set, 1, None);

        assert!(matches!(
            graph.references()[0].targets(),
            [super::NormalizedTarget::Symbol(identity)]
                if identity.as_str() == "rift://symbol/rust/app#Beacon"
        ));
        assert!(matches!(
            graph.edges()[0].target(),
            super::NormalizedTarget::Symbol(identity)
                if identity.as_str() == "rift://symbol/rust/app#Beacon"
        ));
        assert!(matches!(
            graph.edges()[1].target(),
            super::NormalizedTarget::Contribution(target)
                if target.provider().as_str() == "missing"
        ));

        let inside = graph.scope_at(source_unit("src/lib.rs"), 2);
        assert_eq!(inside.index_revision(), graph.index_revision());
        assert_eq!(inside.position(), 2);
        assert_eq!(inside.unit(), &source_unit("src/lib.rs"));
        assert_eq!(inside.contributions().len(), 2);
        let outside = graph.scope_at(source_unit("src/lib.rs"), 100);
        assert_eq!(outside.contributions().len(), 1);
        assert_eq!(
            outside.contributions()[0].reference().provider().as_str(),
            "docs"
        );
    }
    #[test]
    fn full_candidate_bindings_keep_shared_declarations_and_addresses_independent() {
        let owner = SymbolAddress::parse("rift://symbol/rust/demo#open").expect("owner");
        let source = binding("src/lib.rs", 0);
        let rows = ["one", "two"].map(|graph| {
            Contribution::builder(
                ContributionKey::new(
                    provider("syntax"),
                    provider_revision(1),
                    ProviderSymbolId::new(graph).expect("member"),
                ),
                SourceApplicability::Independent,
                facts("open"),
                ContributionOrigin::new(
                    Some(SourceLocation::Project { package: None }),
                    SourceKind::Authored,
                )
                .expect("origin"),
            )
            .identity_anchor(owner.clone())
            .source(source.clone())
            .candidate_binding(
                rift_protocol::symbol_read::SymbolBinding::new(std::collections::BTreeMap::from([
                    ("module".to_owned(), "reader".to_owned()),
                    ("graph".to_owned(), graph.to_owned()),
                ]))
                .expect("binding"),
            )
            .build()
            .expect("admitted contribution")
        });
        let graph = normalize(
            &publications(vec![publication("syntax", 1, Vec::from(rows))]),
            1,
            None,
        );
        assert_eq!(graph.record_count(), 2);
        assert_ne!(
            graph.record_position_for(&reference("syntax", "one")),
            graph.record_position_for(&reference("syntax", "two"))
        );
        assert_eq!(
            graph.identity_for(&reference("syntax", "one")),
            Some(&owner)
        );
        assert_eq!(
            graph.identity_for(&reference("syntax", "two")),
            Some(&owner)
        );
    }

    #[test]
    fn changed_candidate_bindings_rebuild_membership_like_a_cold_publication() {
        let set = |revision, second: &str| {
            let rows = [("one", "one"), ("two", second)].map(|(member, graph)| {
                Contribution::builder(
                    ContributionKey::new(
                        provider("syntax"),
                        provider_revision(revision),
                        ProviderSymbolId::new(member).expect("member"),
                    ),
                    SourceApplicability::Exact {
                        source_revision: source_revision(1),
                        tree_revision: tree_revision(revision),
                    },
                    facts("open"),
                    ContributionOrigin::new(
                        Some(SourceLocation::Project { package: None }),
                        SourceKind::Authored,
                    )
                    .expect("origin"),
                )
                .identity_anchor(
                    SymbolAddress::parse("rift://symbol/rust/demo#open").expect("owner"),
                )
                .source(binding("src/lib.rs", 0))
                .candidate_binding(
                    rift_protocol::symbol_read::SymbolBinding::new(
                        std::collections::BTreeMap::from([("graph".into(), graph.into())]),
                    )
                    .expect("binding"),
                )
                .build()
                .expect("admitted contribution")
            });
            publications(vec![publication("syntax", revision, Vec::from(rows))])
        };
        let first = normalize(&set(1, "two"), 1, None);
        assert_eq!(first.record_count(), 2);
        let joined = check_admitted(&set(2, "one"), 2, &first, false);
        assert_eq!(joined.record_count(), 1);
        let split = check_admitted(&set(3, "two"), 3, &joined, false);
        assert_eq!(split.record_count(), 2);
    }
}
