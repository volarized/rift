//! Canonical local uses of every kind from captured resolver rows, contribution edges and
//! admitted candidate members.

use std::collections::{BTreeMap, BTreeSet};

use rift_analysis::EnclosingDefinitions;
use rift_core::{ContributionReference, DeclarationBinding, ProviderId, SourceUnitId};
use rift_protocol::{
    context::LocalContext,
    identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress},
    index::StoredEdge,
    occurrence::{OccurrenceCandidate, OccurrenceOwner, OccurrenceTarget, StoredOccurrence},
    read::{EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, TextRange, TraversalDirection},
    symbol_read::{SymbolCandidatesParams, SymbolUnavailableReason},
};
use rift_provider::{
    CandidateContribution, NormalizedTarget, OccurrencePublication, SymbolCandidateIdentity,
};

mod flows;
mod reached;
pub use flows::{AddressChoices, OccurrenceFlowEvidence};

type Coordinate = (SourceUnitId, u64, u64);
type Membership = (SymbolCandidateIdentity, ContributionReference);
type Owners = BTreeMap<SourceUnitId, EnclosingDefinitions<(u64, u64)>>;

/// Uses a publication binds between two looks at whether its caller still waits.
const USES_PER_LOOK: usize = 1_024;

/// Why a read of an occurrence publication ended without one.
#[derive(Debug)]
pub enum PublicationEnd {
    /// The snapshot holds no publication for the selection.
    Unavailable(SymbolUnavailableReason),
    /// Nobody waits for the read any more.
    Cancelled,
}

impl PublicationEnd {
    /// The reason of a read nobody could cancel.
    const fn reason(self) -> SymbolUnavailableReason {
        match self {
            Self::Unavailable(reason) => reason,
            Self::Cancelled => SymbolUnavailableReason::ReadFailed,
        }
    }
}

impl From<SymbolUnavailableReason> for PublicationEnd {
    fn from(reason: SymbolUnavailableReason) -> Self {
        Self::Unavailable(reason)
    }
}

/// Ends the read at every [`USES_PER_LOOK`]th use once `cancelled` holds.
fn look(position: usize, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), PublicationEnd> {
    if position.is_multiple_of(USES_PER_LOOK) && cancelled() {
        return Err(PublicationEnd::Cancelled);
    }
    Ok(())
}

/// Reads the uses of one captured language: the language, the syntax provider, and the members
/// the uses bind through.
type ReadUses<'read> = dyn Fn(
        rift_syntax::ShippedLanguage,
        &ProviderId,
        &mut reached::ReachedMembers<'_>,
    ) -> Result<Vec<Use>, SymbolUnavailableReason>
    + 'read;

impl crate::WorkspaceIndex {
    /// Located contribution edges from the resolved overlay and its visible base files.
    fn occurrence_edges(&self) -> Box<dyn Iterator<Item = &rift_provider::NormalizedEdge> + '_> {
        let own = self
            .resolved_edges()
            .map_or_else(|| self.own_graph(), |semantics| semantics.graph());
        let resolved = self.resolved_edges().is_some();
        let own = own.edges().iter().filter(move |edge| {
            !resolved
                || edge.occurrence().is_some_and(|source| {
                    self.invalidated()
                        .is_some_and(|paths| paths.contains(source.unit().key().as_str()))
                })
        });
        let base = self.base().into_iter().flat_map(move |base| {
            base.index().occurrence_edges().filter(move |edge| {
                !edge.occurrence().is_some_and(|source| {
                    self.invalidated()
                        .is_some_and(|paths| paths.contains(source.unit().key().as_str()))
                })
            })
        });
        Box::new(own.chain(base))
    }

    /// The candidate memberships selected by this request.
    fn selected_members(
        &self,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
    ) -> Result<Vec<CandidateContribution>, SymbolUnavailableReason> {
        Ok(self
            .symbol_candidates(request)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?
            .selected_contributions(request)?
            .into_iter()
            .cloned()
            .collect())
    }

    /// The records of every captured use whose target has one of the `targets` addresses, as
    /// [`Self::occurrence_records`] holds them, read from the files that name them alone.
    ///
    /// # Errors
    /// Refuses unreadable metadata of a declaration these uses bind through and a context of
    /// another owner.
    pub fn target_records(
        &self,
        context: &LocalContext,
        targets: &[SymbolAddress],
    ) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
        self.adjacent_records(context, targets, TraversalDirection::In)
    }

    /// The records of every captured use that one of `addresses` owns, or that reaches one of
    /// them, by `direction`, as [`Self::occurrence_records`] holds them. It reads the files
    /// that state those uses alone, each once for all `addresses`.
    ///
    /// # Errors
    /// Refuses unreadable metadata of a declaration these uses bind through and a context of
    /// another owner.
    pub fn adjacent_records(
        &self,
        context: &LocalContext,
        addresses: &[SymbolAddress],
        direction: TraversalDirection,
    ) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
        self.adjacent_records_cancellable(context, addresses, direction, &|| false)
    }

    /// Reads adjacent records while the caller waits, refusing cancellation.
    ///
    /// # Errors
    /// Refuses unavailable metadata and cancelled work.
    pub fn adjacent_records_cancellable(
        &self,
        context: &LocalContext,
        addresses: &[SymbolAddress],
        direction: TraversalDirection,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
        if cancelled() {
            return Err(SymbolUnavailableReason::ReadFailed);
        }
        if addresses.is_empty() {
            return Ok(Vec::new());
        }
        let named = addresses.iter().cloned().collect::<BTreeSet<_>>();
        let outgoing = direction == TraversalDirection::Out;
        let mut records = self.read_records(context, cancelled, &|language, syntax, members| {
            let declared = self
                .declared_candidates(language, named.clone())
                .map_err(|_| SymbolUnavailableReason::ReadFailed)?
                .in_local_context(context)
                .map_err(|_| SymbolUnavailableReason::Selection)?;
            let reach = reached::Reach::new(
                members,
                declared.contributions(),
                named.iter().cloned(),
                (outgoing, !outgoing),
            )?;
            let units = reach.units(self);
            let mut rows = reached::ReachedUses::read_reached(
                self,
                &units,
                syntax.clone(),
                &reach,
                &BTreeMap::new(),
                cancelled,
            )
            .map_err(PublicationEnd::reason)?;
            rows.taken(&reach, members).map_err(PublicationEnd::reason)
        })?;
        if cancelled() {
            return Err(SymbolUnavailableReason::ReadFailed);
        }
        records.retain(|record| {
            if outgoing {
                let owner = record.owner.as_ref();
                owner.is_some_and(|owner| named.contains(&owner.candidate.owner))
            } else {
                named.contains(&record.target.candidate.owner)
            }
        });
        Ok(records)
    }

    /// The records of every captured use the file `unit` states, as
    /// [`Self::occurrence_records`] holds them, read from that file alone.
    ///
    /// # Errors
    /// Refuses unreadable metadata of a declaration these uses bind through and a context of
    /// another owner.
    pub fn unit_records(
        &self,
        context: &LocalContext,
        unit: &SourceUnitId,
    ) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
        let units = BTreeSet::from([unit.clone()]);
        self.read_records(context, &|| false, &|_, syntax, members| {
            let mut rows = reached::ReachedUses::read(self, &units, syntax.clone());
            rows.every(members).map_err(PublicationEnd::reason)
        })
    }

    /// The records of the uses `read` binds through the members of each captured language.
    fn read_records(
        &self,
        context: &LocalContext,
        cancelled: &(dyn Fn() -> bool + Sync),
        read: &ReadUses<'_>,
    ) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
        accept_owner(self.namespace(), context)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let Some(provider) = self.own_graph().publications().provider(&syntax) else {
            return Ok(Vec::new());
        };
        let revision = provider.revision().get();
        let mut records = Vec::new();
        for language in self.captured_languages().into_values() {
            let shipped = rift_syntax::ShippedLanguage::of(&language)
                .ok_or(SymbolUnavailableReason::NoResultsFound)?;
            if cancelled() {
                return Err(SymbolUnavailableReason::ReadFailed);
            }
            let mut members =
                reached::ReachedMembers::new(self, &language, context)?.cancelled_by(cancelled);
            for found in read(shipped, &syntax, &mut members)? {
                if found.binds_member() {
                    records.extend(members.members().records(&found, revision));
                }
            }
        }
        Ok(records)
    }

    /// The captured languages whose static analysis resolves uses, one per family.
    fn captured_languages(&self) -> BTreeMap<String, rift_protocol::read::Language> {
        let mut languages = BTreeMap::new();
        for file in self.files() {
            let language = Self::occurrence_language(file.syntax().language());
            if produces_calls(&language) {
                languages.insert(language.identity_segment(), language);
            }
        }
        languages
    }

    /// Every captured static use and contribution edge of this snapshot as candidate-bound
    /// records, in one pass per captured language whose static analysis resolves uses. Each
    /// use is recorded by the language whose members it binds; a use that establishes no
    /// target has no record.
    ///
    /// # Errors
    /// Refuses missing candidate metadata, a context of another owner, and a context that
    /// admits no member of a captured language, which the log names.
    pub fn occurrence_records(
        &self,
        context: &LocalContext,
    ) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
        self.occurrence_records_cancellable(context, None, &|| false)
            .map_err(PublicationEnd::reason)
    }

    /// Reads those of [`Self::occurrence_records`] whose use is of one of `kinds`, and all of
    /// them without `kinds`.
    ///
    /// Where an address stands for several candidates, as Java overloads do, every record that
    /// binds one of them is read as well, whatever its kind: these records tell which
    /// candidates the address has. In a language without such an address, a use of another kind
    /// is passed over before it is bound.
    ///
    /// The read stops soon after `cancelled` holds. It keeps nothing for another one, so
    /// stopping it leaves no other read without facts.
    ///
    /// # Errors
    /// Refuses what [`Self::occurrence_records`] refuses, and a cancelled read.
    pub fn occurrence_records_cancellable(
        &self,
        context: &LocalContext,
        kinds: Option<&[EdgeKind]>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<StoredOccurrence>, PublicationEnd> {
        accept_owner(self.namespace(), context)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let Some(provider) = self.own_graph().publications().provider(&syntax) else {
            return Ok(Vec::new());
        };
        let revision = provider.revision().get();
        let mut records = Vec::new();
        for language in self.captured_languages().into_values() {
            look(0, cancelled)?;
            let members = self.record_members(&language, context)?;
            let shared = members.shared();
            let read = kinds.filter(|_| shared.is_empty());
            let selects = |found: &Use| {
                kinds.is_none_or(|kinds| found.kinds.iter().any(|kind| kinds.contains(kind)))
                    || found.binds_one_of(&shared)
            };
            let mut repeats = BTreeMap::new();
            for (position, row) in self.static_uses_of(read).enumerate() {
                look(position, cancelled)?;
                let mut found = members.static_use(&row, context, self)?;
                number_use(&mut found, row.kind, &mut repeats);
                if found.binds_member() && selects(&found) {
                    records.extend(members.records(&found, revision));
                }
            }
            for (position, edge) in self.occurrence_edges().enumerate() {
                look(position, cancelled)?;
                let kind = rift_analysis::edge_kind(edge.kind());
                if read.is_some_and(|kinds| !kinds.contains(&kind)) {
                    continue;
                }
                if let Some(found) = members.edge_use(edge, &syntax, context, self)?
                    && found.binds_member()
                    && selects(&found)
                {
                    records.extend(members.records(&found, revision));
                }
            }
        }
        Ok(records)
    }

    /// Records of the language engine and server `claims`, one list per claim in order. A
    /// static claim, a claim outside the local workspace and a claim that names no admitted
    /// member keep an empty list.
    ///
    /// # Errors
    /// Refuses a context of another workspace, unreadable candidate metadata, and a context
    /// that admits no member of a claimed language, which the log names.
    pub fn claim_records(
        &self,
        context: &LocalContext,
        claims: &[StoredEdge],
    ) -> Result<Vec<Vec<StoredOccurrence>>, SymbolUnavailableReason> {
        accept_owner(self.namespace(), context)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let Some(provider) = self.own_graph().publications().provider(&syntax) else {
            return Ok(vec![Vec::new(); claims.len()]);
        };
        let revision = provider.revision().get();
        let mut languages = BTreeMap::new();
        let mut records = Vec::with_capacity(claims.len());
        for row in claims {
            let local = row
                .occurrence
                .as_ref()
                .and_then(|span| span_coordinate(span, context))
                .is_some_and(|(unit, ..)| project_unit(&unit));
            if row.provider == EdgeProvider::Static || !local {
                records.push(Vec::new());
                continue;
            }
            let language = Self::occurrence_language(&row.from.language());
            let language = &language.name;
            if !languages.contains_key(language) {
                languages.insert(
                    language.clone(),
                    self.record_members(&Self::occurrence_language(&row.from.language()), context)?,
                );
            }
            let found = languages[language].claim_use(row, context)?;
            records.push(
                found
                    .filter(Use::binds_member)
                    .map(|found| languages[language].records(&found, revision))
                    .unwrap_or_default(),
            );
        }
        Ok(records)
    }

    /// The members of `language` a whole-workspace record read binds uses through.
    fn record_members(
        &self,
        language: &rift_protocol::read::Language,
        context: &LocalContext,
    ) -> Result<OccurrenceMembers, SymbolUnavailableReason> {
        OccurrenceMembers::new(self, language, context).inspect_err(|reason| {
            let reason = format!("{reason:?}");
            rift_tracing::warn!(
                component = "index",
                operation = "read.occurrences",
                language = %language.identity_segment(),
                reason = %reason,
                "the candidates of this language are unavailable, so the read is refused"
            );
        })
    }

    /// Publishes the captured static uses, contribution edges and `claims` of language engines
    /// and servers, of every kind, adjacent to the candidates `request` selects, in `directions`: uses their contributions own and uses
    /// that reach them, with their exact admitted candidate membership. Each record is keyed by
    /// its authored range, so claims of other providers for the same use compare with it. A
    /// read derives the publication from the analysis rows of its snapshot, so an edit costs no
    /// publication work until a read.
    ///
    /// # Errors
    /// Refuses missing candidate metadata, invalid context or selection.
    pub fn occurrence_publication(
        &self,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
        claims: &super::ProviderClaims,
    ) -> Result<OccurrencePublication, SymbolUnavailableReason> {
        self.occurrence_publication_cancellable(context, request, directions, claims, &|| false)
            .map_err(PublicationEnd::reason)
    }

    /// Reads [`Self::occurrence_publication`], and stops soon after `cancelled` holds. The
    /// read keeps nothing for another one, so stopping it leaves no other read without facts.
    ///
    /// # Errors
    /// Refuses what [`Self::occurrence_publication`] refuses, and a cancelled read.
    pub fn occurrence_publication_cancellable(
        &self,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
        claims: &super::ProviderClaims,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<OccurrencePublication, PublicationEnd> {
        let language = request.fqdn.language();
        if self.language_policy().languages().iter().any(|entry| {
            entry.enabled()
                && !entry.has_syntax()
                && entry.identity() == language.identity_segment()
        }) {
            return Ok(self.admitted(context, Vec::new(), (claims, false))?);
        }
        look(0, cancelled)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let selected = self.selected_members(context, request)?;
        // A declaration establishes the requested address even in a language
        // without static calls. Keep any adjacent claims supplied by an engine.
        if selected.is_empty() {
            accept_language(&request.fqdn)?;
        }
        let provider = self
            .own_graph()
            .publications()
            .provider(&syntax)
            .ok_or(SymbolUnavailableReason::NoResultsFound)?;
        accept_owner(self.namespace(), context)?;
        let mut publication = Publication {
            selected: selected.iter().map(membership).collect(),
            outgoing: directions.contains(&TraversalDirection::Out),
            incoming: directions.contains(&TraversalDirection::In),
            revision: provider.revision().get(),
            records: Vec::new(),
            reached: BTreeMap::new(),
            contested: None,
            complete: produces_calls(&language) && calls_complete(self)?,
        };
        let mut members = reached::ReachedMembers::new(self, &request.fqdn.language(), context)?
            .cancelled_by(cancelled);
        let reach = reached::Reach::new(
            &mut members,
            selected.iter(),
            [],
            (publication.outgoing, publication.incoming),
        )?;
        let units = reach.units(self);
        let claimed = reached::claimed_places(self, &claims.rows, context)?;
        let mut rows =
            reached::ReachedUses::read_reached(self, &units, syntax, &reach, &claimed, cancelled)?;
        let mut uses = rows.taken(&reach, &mut members)?;
        uses.extend(reached::claimed_uses(&claims.rows, &mut members)?);
        for (position, found) in uses.iter().enumerate() {
            look(position, cancelled)?;
            publication.add(members.members(), found)?;
        }
        if !publication.reached.is_empty() {
            let reached = std::mem::take(&mut publication.reached);
            // An engine can name a place no captured row of the files above holds.
            let others = reached
                .keys()
                .filter(|unit| !units.contains(*unit))
                .cloned()
                .collect::<BTreeSet<_>>();
            uses.extend(rows.competing(&reached, &mut members)?);
            uses.extend(
                reached::ReachedUses::read(self, &others, rows.syntax().clone())
                    .competing(&reached, &mut members)?,
            );
            publication.contested = Some(reached);
            for (position, found) in uses.iter().enumerate() {
                look(position, cancelled)?;
                publication.add(members.members(), found)?;
            }
        }
        let complete = publication.complete;
        Ok(self.admitted(context, publication.records, (claims, complete))?)
    }

    /// The captured uses of the address `request` names, or of one of the `written` names that
    /// stand for it in the project, when no candidate of this snapshot declares it: a symbol
    /// of a library. An installed source selects only its own callers. A project declaration
    /// or local selection is served by the regular publication.
    ///
    /// It reads the files that state such a use alone, and stops soon after `cancelled` holds.
    ///
    /// # Errors
    /// Refuses unreadable metadata of a declaration that holds a use, a context of another
    /// owner, and a cancelled read.
    pub fn undeclared_publication(
        &self,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
        written: &[SymbolAddress],
        claims: &super::ProviderClaims,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<OccurrencePublication>, PublicationEnd> {
        let selected = request
            .source
            .as_ref()
            .filter(|source| source.namespace() != SourceNamespace::Local);
        if selected.is_none()
            && (request.source.is_some()
                || request.binding.is_some()
                || !self.selected_members(context, request)?.is_empty())
        {
            return Ok(None);
        }
        accept_owner(self.namespace(), context)?;
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
        let Some(provider) = self.own_graph().publications().provider(&syntax) else {
            return Ok(None);
        };
        let revision = provider.revision().get();
        let names = written
            .iter()
            .chain([&request.fqdn])
            .cloned()
            .collect::<BTreeSet<_>>();
        let mut records = Vec::new();
        for language in self.captured_languages().into_values() {
            let mut members =
                reached::ReachedMembers::new(self, &language, context)?.cancelled_by(cancelled);
            let reach = reached::Reach::new(
                &mut members,
                std::iter::empty(),
                names.iter().cloned(),
                (false, true),
            )?;
            let units = reach.units(self);
            let mut rows = reached::ReachedUses::read_reached(
                self,
                &units,
                syntax.clone(),
                &reach,
                &BTreeMap::new(),
                cancelled,
            )?;
            let mut uses = rows.taken(&reach, &mut members)?;
            uses.extend(reached::claimed_uses(
                claims.rows.iter().filter(|row| {
                    names.contains(&row.to)
                        && Self::occurrence_language(&row.from.language()) == language
                }),
                &mut members,
            )?);
            for (position, found) in uses.iter().enumerate() {
                look(position, cancelled)?;
                if !found.binds_member() {
                    continue;
                }
                for record in members.members().records(found, revision) {
                    // A name alone cannot identify one installed declaration among several.
                    if names.contains(&record.target.candidate.owner)
                        && selected.is_none_or(|source| {
                            record.target.source.as_ref().is_some_and(|target| {
                                SymbolCandidatesParams::accepts_selected_source(source, target)
                            })
                        })
                    {
                        records.extend(ranges(record, found.callee)?);
                    }
                }
            }
        }
        let complete = calls_complete(self)?;
        Ok(Some(self.admitted(context, records, (claims, complete))?))
    }

    /// The publication of `records`, with the coverage of `claims` and whether static analysis
    /// covered the read.
    fn admitted(
        &self,
        context: &LocalContext,
        records: Vec<StoredOccurrence>,
        (claims, complete): (&super::ProviderClaims, bool),
    ) -> Result<OccurrencePublication, SymbolUnavailableReason> {
        let mut coverage = claims.coverage.clone();
        coverage.insert(EdgeProvider::Static, complete);
        OccurrencePublication::new(
            records,
            coverage,
            context.clone(),
            self.occurrence_evidence()?,
        )
    }
}

/// Admitted candidate members of one language in one read context: by coordinate, enclosing
/// scope, logical owner and provider member. Publication and flow evidence bind every use
/// through the same members.
pub(crate) struct OccurrenceMembers {
    contributions: Vec<CandidateContribution>,
    coordinates: Vec<Coordinate>,
    /// One member with the qualified address of each admitted file.
    files: BTreeMap<SourceUnitId, usize>,
    members: BTreeMap<Coordinate, Vec<usize>>,
    scopes: Owners,
    by_owner: BTreeMap<SymbolAddress, Vec<usize>>,
    by_reference: BTreeMap<ContributionReference, Vec<usize>>,
    module_owners: BTreeMap<(SymbolAddress, SourceUnitId), usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MemberRole {
    Declaration,
    Module,
    FileOwner,
}

/// One use before its endpoints are bound to records: where it is, what it relates, and the
/// member positions that own it and that it reaches.
pub(crate) struct Use {
    source: SourceAddress,
    unit: Coordinate,
    key: String,
    callee: Option<rift_syntax::ByteRange>,
    kind: ExactKind,
    kinds: Vec<EdgeKind>,
    derivation: EdgeDerivation,
    confidence: Option<f64>,
    producer: Option<rift_protocol::producer::FactProducer>,
    provider: EdgeProvider,
    owners: Vec<usize>,
    targets: Vec<(usize, Option<SourceAddress>)>,
    /// The package, runtime or file module symbol reached when the snapshot holds no member
    /// of it.
    unresolved: Option<(
        SymbolAddress,
        Option<rift_protocol::identity::SymbolAddressNamespace>,
    )>,
    revision: Option<rift_protocol::revision::Revision>,
    target_source: Option<SourceAddress>,
}

impl Use {
    /// Whether a member of the language this use was read under owns it or is its target.
    fn binds_member(&self) -> bool {
        !self.owners.is_empty() || !self.targets.is_empty()
    }

    /// Whether one of `positions` owns it or is its target.
    fn binds_one_of(&self, positions: &BTreeSet<usize>) -> bool {
        let mut targets = self.targets.iter().map(|(position, _)| position);
        self.owners.iter().any(|owner| positions.contains(owner))
            || targets.any(|target| positions.contains(target))
    }
}

impl OccurrenceMembers {
    /// Reads the contributions of `language` admitted in `context` that have a local file
    /// coordinate, and its file modules.
    ///
    /// # Errors
    /// Refuses unreadable candidate metadata and a context that selects no admitted members.
    pub(crate) fn new(
        index: &crate::WorkspaceIndex,
        language: &rift_protocol::read::Language,
        context: &LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        let catalog = index
            .occurrence_candidates(
                rift_syntax::ShippedLanguage::of(language)
                    .ok_or(SymbolUnavailableReason::NoResultsFound)?,
            )
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        let mut members = Self::empty();
        members.admit(catalog.into_contributions(), MemberRole::Declaration)?;
        members.scopes = owner_scopes(members.members.keys());
        members.with_modules(index, language, context)
    }

    /// Members of no declaration yet.
    const fn empty() -> Self {
        Self {
            contributions: Vec::new(),
            coordinates: Vec::new(),
            files: BTreeMap::new(),
            members: BTreeMap::new(),
            scopes: BTreeMap::new(),
            by_owner: BTreeMap::new(),
            by_reference: BTreeMap::new(),
            module_owners: BTreeMap::new(),
        }
    }

    /// Adds local contributions according to their role. A file owner binds only uses
    /// owned by its module in its own file; it never becomes a second target.
    fn admit(
        &mut self,
        contributions: impl Iterator<Item = CandidateContribution>,
        role: MemberRole,
    ) -> Result<(), SymbolUnavailableReason> {
        for contribution in contributions {
            let Some(coordinate) = local_coordinate(&contribution.source().uri)? else {
                continue;
            };
            let position = self.contributions.len();
            self.files.entry(coordinate.0.clone()).or_insert(position);
            if role == MemberRole::Declaration {
                self.members
                    .entry(coordinate.clone())
                    .or_default()
                    .push(position);
            }
            if role == MemberRole::FileOwner {
                self.module_owners.insert(
                    (
                        contribution.identity().owner().clone(),
                        coordinate.0.clone(),
                    ),
                    position,
                );
            } else {
                self.by_owner
                    .entry(contribution.identity().owner().clone())
                    .or_default()
                    .push(position);
                self.by_reference
                    .entry(contribution.member().clone())
                    .or_default()
                    .push(position);
            }
            self.contributions.push(contribution);
            self.coordinates.push(coordinate);
        }
        Ok(())
    }

    /// Orders the placed members of the file `unit` by enclosing scope.
    fn link(&mut self, unit: &SourceUnitId) {
        let held = (unit.clone(), 0, 0)..=(unit.clone(), u64::MAX, u64::MAX);
        let scopes = owner_scopes(self.members.range(held).map(|(coordinate, _)| coordinate));
        self.scopes.extend(scopes);
    }

    /// Adds the file modules of `language` as members a use names as owner or target. A
    /// module encloses nothing, so no coordinate reaches it.
    fn with_modules(
        mut self,
        index: &crate::WorkspaceIndex,
        language: &rift_protocol::read::Language,
        context: &LocalContext,
    ) -> Result<Self, SymbolUnavailableReason> {
        let modules = index
            .module_candidates(&language.name)
            .map_err(|_| SymbolUnavailableReason::ReadFailed)?
            .in_local_context(context)
            .map_err(|_| SymbolUnavailableReason::Selection)?;
        self.admit_modules(index, modules.into_contributions())?;
        Ok(self)
    }

    fn admit_modules(
        &mut self,
        index: &crate::WorkspaceIndex,
        modules: impl Iterator<Item = CandidateContribution>,
    ) -> Result<(), SymbolUnavailableReason> {
        for module in modules {
            let role = if index.declares(module.address()) {
                MemberRole::FileOwner
            } else {
                MemberRole::Module
            };
            self.admit(std::iter::once(module), role)?;
        }
        Ok(())
    }

    pub(crate) fn contributions(&self) -> &[CandidateContribution] {
        &self.contributions
    }

    /// Positions of the contributions at exactly `coordinate`.
    pub(crate) fn at(&self, coordinate: &Coordinate) -> &[usize] {
        self.members.get(coordinate).map_or(&[], Vec::as_slice)
    }

    /// Positions of the contributions whose candidate owner is `fqdn`.
    pub(crate) fn owned_by(&self, fqdn: &SymbolAddress) -> &[usize] {
        self.by_owner.get(fqdn).map_or(&[], Vec::as_slice)
    }

    /// The contributions whose candidate owner is `fqdn`.
    fn declared_at(&self, fqdn: &SymbolAddress) -> impl Iterator<Item = &CandidateContribution> {
        self.owned_by(fqdn)
            .iter()
            .map(|position| &self.contributions[*position])
    }

    /// Positions of the contributions whose address stands for more than one candidate.
    fn shared(&self) -> BTreeSet<usize> {
        let candidate = |position: &usize| self.contributions[*position].identity();
        self.by_owner
            .values()
            .filter(|held| held.iter().any(|one| candidate(one) != candidate(&held[0])))
            .flatten()
            .copied()
            .collect()
    }

    /// Positions of the innermost contributions that hold `coordinate`.
    pub(crate) fn owning(&self, (unit, start, end): &Coordinate) -> &[usize] {
        self.scopes
            .get(unit)
            .and_then(|scopes| scopes.resolve(*start, *end))
            .and_then(|&(start, end)| self.members.get(&(unit.clone(), start, end)))
            .map_or(&[], Vec::as_slice)
    }

    /// Positions of the owner a relation names: the ones enclosing `at` when any do, else its
    /// contributions in the unit of `at`, else all of them. A Rust module file names its module,
    /// whose contribution is the `mod` declaration in the parent file.
    fn named(&self, owner: &SymbolAddress, (unit, start, end): &Coordinate) -> Vec<usize> {
        let file_owner = self.module_owners.get(&(owner.clone(), unit.clone()));
        let named = self.owned_by(owner);
        let local = named
            .iter()
            .filter(|position| &self.coordinates[**position].0 == unit)
            .copied()
            .collect::<Vec<_>>();
        if local.is_empty() {
            return file_owner.map_or_else(|| named.to_vec(), |position| vec![*position]);
        }
        let enclosing = local
            .iter()
            .filter(|position| {
                let (_, from, to) = &self.coordinates[**position];
                from <= start && end <= to
            })
            .copied()
            .collect::<Vec<_>>();
        if enclosing.is_empty() {
            file_owner.map_or(local, |position| vec![*position])
        } else {
            enclosing
        }
    }

    /// The `owners` declared in `module` or an inline module of it, every one of them for a
    /// use that states no module. A source several crates or module paths reach has one
    /// member per placement at each declaration, and the nearest module below `module`
    /// holds the one of the placement the use was resolved in.
    fn placed(&self, owners: &[usize], module: Option<&SymbolAddress>) -> Vec<usize> {
        let Some(module) = module else {
            return owners.to_vec();
        };
        let base = module.path();
        let depth = |position: &usize| {
            let owner = self.contributions[*position].identity().owner();
            let path = owner.path();
            (owner.language() == module.language() && path.module().starts_with(base.module()))
                .then(|| path.module().len())
        };
        let nearest = owners.iter().filter_map(depth).min();
        owners
            .iter()
            .filter(|position| nearest.is_some() && depth(position) == nearest)
            .copied()
            .collect()
    }

    /// Uses in a declared file share the local context of its declarations.
    fn source_at(
        &self,
        coordinate: &Coordinate,
        context: &LocalContext,
    ) -> Result<SourceAddress, SymbolUnavailableReason> {
        let (unit, start, end) = coordinate;
        if let Some(position) = self.files.get(unit) {
            return self.contributions[*position]
                .source()
                .uri
                .with_range(TextRange {
                    start: *start,
                    end: *end,
                })
                .map_err(|_| SymbolUnavailableReason::CorruptPublication);
        }
        local_source(coordinate, context)
    }

    /// The use of one captured static row.
    fn static_use(
        &self,
        row: &rift_analysis::StaticUse<'_>,
        context: &LocalContext,
        index: &crate::WorkspaceIndex,
    ) -> Result<Use, SymbolUnavailableReason> {
        let unit = coordinate(index, row.source);
        let owners = match row.owner {
            Some(owner) => self.named(owner, &unit),
            None => self.placed(self.owning(&unit), row.owner_module),
        };
        let callee = row.callee.map(|range| {
            let at = original_range(
                index,
                row.source.unit(),
                TextRange {
                    start: range.start,
                    end: range.end,
                },
            );
            rift_syntax::ByteRange {
                start: at.start,
                end: at.end,
            }
        });
        let range = callee.unwrap_or(rift_syntax::ByteRange {
            start: unit.1,
            end: unit.2,
        });
        let target = row.target_source.map(|target| coordinate(index, target));
        let targets = self.normalized_targets(&row.target, target.as_ref(), context)?;
        Ok(Use {
            source: self.source_at(&unit, context)?,
            unit,
            key: format!("{}-{}", range.start, range.end),
            callee,
            kind: ExactKind(row.kind.as_ref().to_owned()),
            kinds: vec![row.kind],
            derivation: row.derivation,
            confidence: None,
            producer: None,
            provider: EdgeProvider::Static,
            owners,
            revision: row.target_revision.cloned(),
            target_source: None,
            unresolved: unresolved(
                &row.target,
                &targets,
                row.target_owner
                    .map(rift_protocol::identity::SymbolNamespace::address_namespace)
                    .as_ref(),
            ),
            targets,
        })
    }

    /// The use of one published contribution edge, or `None` for an edge without a located use.
    fn edge_use(
        &self,
        edge: &rift_provider::NormalizedEdge,
        syntax: &ProviderId,
        context: &LocalContext,
        index: &crate::WorkspaceIndex,
    ) -> Result<Option<Use>, SymbolUnavailableReason> {
        let (Some(occurrence), Some(derivation)) = (edge.occurrence(), edge.derivation()) else {
            return Ok(None);
        };
        let reference = edge.source().reference();
        let unit = coordinate(index, occurrence);
        let target = edge.target_source().map(|target| coordinate(index, target));
        let targets = self.normalized_targets(edge.target(), target.as_ref(), context)?;
        let kind = rift_analysis::edge_kind(edge.kind());
        Ok(Some(Use {
            source: self.source_at(&unit, context)?,
            key: format!("{}-{}", unit.1, unit.2),
            unit,
            callee: None,
            kind: ExactKind(kind.as_ref().to_owned()),
            kinds: vec![kind],
            derivation,
            confidence: None,
            producer: None,
            provider: if reference.provider() == syntax {
                EdgeProvider::Static
            } else {
                EdgeProvider::Engine
            },
            owners: self
                .by_reference
                .get(reference)
                .cloned()
                .unwrap_or_default(),
            revision: None,
            target_source: None,
            unresolved: unresolved(edge.target(), &targets, None),
            targets,
        }))
    }

    /// The use of one language engine or server claim at its physical occurrence, keyed by its
    /// authored range like the static claims of the same site. A claim outside the local
    /// workspace or without an occurrence establishes no local use.
    pub(crate) fn claim_use(
        &self,
        row: &StoredEdge,
        context: &LocalContext,
    ) -> Result<Option<Use>, SymbolUnavailableReason> {
        let Some(unit) = row
            .occurrence
            .as_ref()
            .and_then(|span| span_coordinate(span, context))
        else {
            return Ok(None);
        };
        let mut owners = self.named(&row.from, &unit);
        if owners.is_empty() {
            owners = self.owning(&unit).to_vec();
        }
        let target = match row.target_source.as_ref() {
            Some(source) if source.unit.namespace() == SourceNamespace::Local => Some(
                span_coordinate(source, context)
                    .ok_or(SymbolUnavailableReason::CorruptPublication)?,
            ),
            _ => None,
        };
        let target_owner = row
            .target_revision
            .as_ref()
            .and_then(rift_protocol::revision::Revision::owner)
            .or_else(|| {
                row.target_source.as_ref().and_then(|span| {
                    SourceUnitId::parse(span.unit.as_str())
                        .ok()?
                        .source_owner()
                        .cloned()
                })
            });
        let targets = self.normalized_targets(
            &NormalizedTarget::Symbol(row.to.clone()),
            target.as_ref(),
            context,
        )?;
        Ok(Some(Use {
            source: self.source_at(&unit, context)?,
            key: format!("{}-{}", unit.1, unit.2),
            unit,
            callee: None,
            kind: row.kind.clone(),
            kinds: row.kinds.clone(),
            derivation: row.derivation,
            confidence: row.confidence,
            producer: row.producer.clone(),
            provider: row.provider,
            owners,
            revision: row.target_revision.clone(),
            target_source: row
                .target_source
                .as_ref()
                .map(|span| span.unit.with_range(span.range.clone()))
                .transpose()
                .map_err(|_| SymbolUnavailableReason::CorruptPublication)?,
            unresolved: unresolved(
                &NormalizedTarget::Symbol(row.to.clone()),
                &targets,
                target_owner.as_ref(),
            ),
            targets,
        }))
    }

    /// The members `target` names. A source inside a member that holds no declaration of its
    /// own, such as an anonymous function, names that member with the source as its scope.
    fn normalized_targets(
        &self,
        target: &NormalizedTarget,
        source: Option<&Coordinate>,
        context: &LocalContext,
    ) -> Result<Vec<(usize, Option<SourceAddress>)>, SymbolUnavailableReason> {
        let matches = |position: &&usize| match target {
            NormalizedTarget::Symbol(owner) => {
                self.contributions[**position].identity().owner() == owner
            }
            NormalizedTarget::Contribution(reference) => {
                self.contributions[**position].member() == reference
            }
        };
        let found = match source {
            Some(source) => self
                .at(source)
                .iter()
                .filter(matches)
                .copied()
                .collect::<Vec<_>>(),
            None => match target {
                NormalizedTarget::Symbol(owner) => self.by_owner.get(owner),
                NormalizedTarget::Contribution(reference) => self.by_reference.get(reference),
            }
            .cloned()
            .unwrap_or_default(),
        };
        if !found.is_empty() {
            return Ok(found.into_iter().map(|position| (position, None)).collect());
        }
        // No member is declared at `source`: the callable that holds it is entered there.
        let Some(source) = source else {
            return Ok(Vec::new());
        };
        let holders = self.owning(source);
        if holders.is_empty() {
            return Ok(Vec::new());
        }
        let scope = self.source_at(source, context)?;
        Ok(holders
            .iter()
            .map(|position| (*position, Some(scope.clone())))
            .collect())
    }

    /// The candidate-bound records of `found`: one per target and owner. Empty when the use
    /// establishes no target.
    pub(crate) fn records(&self, found: &Use, provider_revision: u64) -> Vec<StoredOccurrence> {
        // Equal source spans can have independent candidates. Keep every admitted owner.
        let owners = if found.owners.is_empty() {
            vec![None]
        } else {
            found
                .owners
                .iter()
                .map(|position| Some(OccurrenceOwner::from(&self.contributions[*position])))
                .collect()
        };
        let members = found.targets.iter().map(|(target, scope)| {
            let target = &self.contributions[*target];
            Some(OccurrenceTarget {
                revision: None,
                candidate: OccurrenceCandidate::from(target.identity()),
                symbol: target.address().clone(),
                source: Some(target.source().uri.clone()),
                scope: scope.clone(),
            })
        });
        // A provider can establish an installed declaration even when the snapshot has no
        // member for it. Keep its exact source alongside its selected release.
        let unresolved = found.unresolved.as_ref().map(|(symbol, owner)| {
            let candidate = if owner
                .as_ref()
                .is_none_or(rift_protocol::identity::SymbolNamespace::is_local)
            {
                OccurrenceCandidate::from(&crate::workspace::module_identity(symbol).ok()?)
            } else {
                rift_provider::release_candidate(symbol).ok()?
            };
            Some(OccurrenceTarget {
                revision: found.revision.clone(),
                candidate,
                symbol: symbol.clone(),
                source: found.target_source.clone(),
                scope: None,
            })
        });
        let mut records = Vec::new();
        for target in members.chain(unresolved).flatten() {
            for owner in &owners {
                records.push(StoredOccurrence {
                    source: found.source.clone(),
                    key: found.key.clone(),
                    owner: owner.clone(),
                    target: target.clone(),
                    kind: found.kind.clone(),
                    kinds: found.kinds.clone(),
                    provider: found.provider,
                    provider_revision,
                    producer: found.producer.clone(),
                    derivation: found.derivation,
                    confidence: found.confidence,
                });
            }
        }
        records
    }
}

/// Claims of the selected memberships and every competing claim at an incoming use.
struct Publication {
    selected: BTreeSet<Membership>,
    outgoing: bool,
    incoming: bool,
    revision: u64,
    records: Vec<StoredOccurrence>,
    reached: BTreeMap<SourceUnitId, BTreeSet<String>>,
    contested: Option<BTreeMap<SourceUnitId, BTreeSet<String>>>,
    complete: bool,
}

impl Publication {
    /// Adds the claims of `found`, bound through `members`.
    fn add(
        &mut self,
        members: &OccurrenceMembers,
        found: &Use,
    ) -> Result<(), SymbolUnavailableReason> {
        if self.contested.as_ref().is_some_and(|keys| {
            !keys
                .get(&found.unit.0)
                .is_some_and(|keys| keys.contains(&found.key))
        }) {
            return Ok(());
        }
        let selected = |position: &usize| {
            self.selected
                .contains(&membership(&members.contributions[*position]))
        };
        let leaves = self.outgoing && found.owners.iter().any(selected);
        let reaches = self.incoming && found.targets.iter().any(|(position, _)| selected(position));
        let competing = self.contested.is_some();
        if competing == (leaves || reaches) {
            return Ok(());
        }
        if reaches {
            self.reached
                .entry(found.unit.0.clone())
                .or_default()
                .insert(found.key.clone());
        }
        if found.provider == EdgeProvider::Static && !competing {
            self.complete &= !found.targets.is_empty() || found.unresolved.is_some();
        }
        for record in members.records(found, self.revision) {
            if !reaches
                && !competing
                && record.owner.as_ref().is_some_and(|owner| {
                    !found.owners.iter().any(|position| {
                        selected(position)
                            && OccurrenceOwner::from(&members.contributions[*position]) == *owner
                    })
                })
            {
                continue;
            }
            self.records.extend(ranges(record, found.callee)?);
        }
        Ok(())
    }
}

/// The package, runtime or file module symbol `target` names when no member in `targets`
/// holds it.
fn unresolved(
    target: &NormalizedTarget,
    targets: &[(usize, Option<SourceAddress>)],
    owner: Option<&rift_protocol::identity::SymbolAddressNamespace>,
) -> Option<(
    SymbolAddress,
    Option<rift_protocol::identity::SymbolAddressNamespace>,
)> {
    if !targets.is_empty() {
        return None;
    }
    let NormalizedTarget::Symbol(symbol) = target else {
        return None;
    };
    let release = owner.is_some_and(|owner| {
        matches!(
            owner,
            rift_protocol::identity::SymbolNamespace::Package { .. }
                | rift_protocol::identity::SymbolNamespace::Runtime { .. }
        )
    });
    let module = !release && symbol.path().declarations().is_empty();
    (release || module).then(|| (symbol.clone(), owner.cloned()))
}

fn membership(member: &CandidateContribution) -> Membership {
    (member.identity().clone(), member.member().clone())
}

/// Distinguishes repeated expansions of the same expression and kind.
fn number_use(
    found: &mut Use,
    kind: EdgeKind,
    repeats: &mut BTreeMap<(Coordinate, String, EdgeKind), usize>,
) {
    let repeat = repeats
        .entry((found.unit.clone(), found.key.clone(), kind))
        .or_default();
    if *repeat > 0 {
        found.key = format!("{}#{repeat}", found.key);
    }
    *repeat += 1;
}

/// The coordinate of a span in a workspace unit, absent for another source.
fn span_coordinate(
    span: &rift_protocol::read::SourceUnitSpan,
    context: &LocalContext,
) -> Option<Coordinate> {
    context.accept_source(&span.unit).ok()?;
    let source = span.unit.with_range(span.range.clone()).ok()?;
    local_coordinate(&source).ok().flatten()
}

fn original_range(
    index: &crate::WorkspaceIndex,
    unit: &SourceUnitId,
    range: TextRange,
) -> TextRange {
    if let Ok(path) = rift_core::ProjectPath::new(unit.key().as_str())
        && let Some(file) = index.file(&path)
    {
        file.original_range(range)
    } else {
        range
    }
}

fn coordinate(index: &crate::WorkspaceIndex, binding: &DeclarationBinding) -> Coordinate {
    let range = original_range(
        index,
        binding.unit(),
        TextRange {
            start: binding.range().start(),
            end: binding.range().end(),
        },
    );
    (binding.unit().clone(), range.start, range.end)
}

/// The local file coordinate of a contribution address; `None` for a fileless origin.
pub(crate) fn local_coordinate(
    source: &SourceAddress,
) -> Result<Option<Coordinate>, SymbolUnavailableReason> {
    let (SourceNamespace::Local, SourceTarget::Path(path), Some(range)) =
        (source.namespace(), source.target(), source.range())
    else {
        return Ok(None);
    };
    let path = rift_core::ProjectPath::new(path)
        .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    let unit = SourceUnitId::for_project(&path)
        .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    Ok(Some((unit, range.start, range.end)))
}

fn owner_scopes<'a>(coordinates: impl Iterator<Item = &'a Coordinate>) -> Owners {
    let mut units = BTreeMap::<_, Vec<_>>::new();
    for (unit, start, end) in coordinates {
        units
            .entry(unit.clone())
            .or_default()
            .push((*start, *end, (*start, *end)));
    }
    units
        .into_iter()
        .map(|(unit, spans)| (unit, EnclosingDefinitions::new(spans)))
        .collect()
}

/// Whether `unit` is a file of the local project.
fn project_unit(unit: &SourceUnitId) -> bool {
    rift_core::ProjectPath::new(unit.key().as_str())
        .and_then(|path| SourceUnitId::for_project(&path))
        .ok()
        .as_ref()
        == Some(unit)
}

fn local_source(
    (unit, start, end): &Coordinate,
    context: &LocalContext,
) -> Result<SourceAddress, SymbolUnavailableReason> {
    if !project_unit(unit) {
        return Err(SymbolUnavailableReason::NoResultsFound);
    }
    let source = SourceAddress::builder(
        SourceNamespace::Local,
        SourceTarget::Path(unit.key().as_str().to_owned()),
    )
    .range(TextRange {
        start: *start,
        end: *end,
    })
    .build()
    .map_err(|_| SymbolUnavailableReason::CorruptPublication)?;
    context
        .qualify_source(&source)
        .map_err(|_| SymbolUnavailableReason::Selection)
}

/// Refuses an undeclared address whose language emits no static calls.
fn accept_language(
    address: &rift_protocol::identity::SymbolAddress,
) -> Result<(), SymbolUnavailableReason> {
    if produces_calls(&address.language()) {
        return Ok(());
    }
    rift_tracing::warn!(
        component = "index",
        operation = "read.edges",
        symbol = %address,
        "static analysis of this language emits no call occurrences"
    );
    Err(SymbolUnavailableReason::NoResultsFound)
}

/// Whether static analysis of `language` emits call evidence and forms public addresses for
/// its symbols. No edges are made for any other language.
#[must_use]
pub fn produces_calls(language: &rift_protocol::read::Language) -> bool {
    use rift_syntax::ShippedLanguage;
    ShippedLanguage::of(language).is_some_and(|shipped| {
        matches!(
            shipped,
            ShippedLanguage::Rust
                | ShippedLanguage::JavaScript
                | ShippedLanguage::TypeScript
                | ShippedLanguage::TypeScriptTsx
                | ShippedLanguage::Python
                | ShippedLanguage::Java
                | ShippedLanguage::Kotlin
        )
    })
}

/// Whether static call evidence covers every language that produces calls. Data and markup
/// files hold no calls, so they neither prove nor deny coverage.
fn calls_complete(index: &crate::WorkspaceIndex) -> Result<bool, SymbolUnavailableReason> {
    let mut complete = index.file_count() > 0;
    let mut languages = BTreeSet::new();
    for file in index.files() {
        let language = file.syntax().language();
        if !produces_calls(language) || !languages.insert(language.identity_segment()) {
            continue;
        }
        complete &= index.static_call_evidence_complete(file.path())
            && index
                .identity_coverage_complete(file.syntax().language())
                .map_err(|_| SymbolUnavailableReason::ReadFailed)?;
    }
    Ok(complete)
}

fn accept_owner(
    owner: &rift_protocol::identity::SymbolNamespace,
    context: &LocalContext,
) -> Result<(), SymbolUnavailableReason> {
    use rift_protocol::identity::SymbolNamespace;
    let (project, profile) = match owner {
        SymbolNamespace::Local => (None, None),
        SymbolNamespace::NamedLocal { name } => (Some(name.as_str()), None),
        SymbolNamespace::ProfileLocal { name } => (None, Some(name.as_str())),
        SymbolNamespace::NamedProfileLocal { project, name } => {
            (Some(project.as_str()), Some(name.as_str()))
        }
        _ => return Err(SymbolUnavailableReason::Selection),
    };
    if project.is_some_and(|project| context.source().selector("project") != Some(project))
        || context.source().selector("profile") != profile
    {
        return Err(SymbolUnavailableReason::Selection);
    }
    Ok(())
}

fn ranges(
    row: StoredOccurrence,
    callee: Option<rift_syntax::ByteRange>,
) -> Result<Vec<StoredOccurrence>, SymbolUnavailableReason> {
    let Some(callee) = callee else {
        return Ok(vec![row]);
    };
    let range = TextRange {
        start: callee.start,
        end: callee.end,
    };
    if row.source.range() == Some(&range) {
        return Ok(vec![row]);
    }
    let token = StoredOccurrence {
        source: row
            .source
            .with_range(range)
            .map_err(|_| SymbolUnavailableReason::CorruptPublication)?,
        ..row.clone()
    };
    Ok(vec![row, token])
}

#[cfg(test)]
mod type_edges;
#[cfg(test)]
mod whole_pass_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn shared_flow_overlay() -> (crate::WorkspaceIndex, [tempfile::TempDir; 2]) {
        let main = tempfile::tempdir().expect("main");
        let agent = tempfile::tempdir().expect("agent-a");
        std::fs::write(
            main.path().join("flow.mjs"),
            "export function entry() { middle(); }\nfunction middle() { finish(); }\nfunction finish() {}\n",
        )
        .expect("shared source");
        std::fs::write(main.path().join("changed.mjs"), "export const value = 1;\n")
            .expect("main source");
        std::fs::write(
            agent.path().join("changed.mjs"),
            "export const value = 2;\n",
        )
        .expect("worktree source");
        let build = |root: &std::path::Path| {
            crate::WorkspaceIndex::build(
                root,
                crate::WorkspaceIndexLimits::default(),
                &rift_core::SourceVisibility::default(),
                &rift_core::TextFileInclusion::default(),
            )
            .expect("index")
        };
        let index = build(agent.path())
            .over(
                crate::WorkspaceBase::new(Some(7), std::sync::Arc::new(build(main.path()))),
                BTreeSet::new(),
            )
            .resolve_edges()
            .expect("overlay edges");
        (index, [main, agent])
    }

    #[test]
    fn shared_edges_and_source_flow_endpoints_read_the_base() {
        use rift_provider::traversal::{self, FlowEnd, FlowFilter, FlowWalkLimits};

        let (index, _roots) = shared_flow_overlay();
        assert!(index.takes_from_base(&rift_core::ProjectPath::new("flow.mjs").expect("path")));
        let context = LocalContext::capture(
            SourceAddress::parse(
                "rift://source?namespace=local&project=local&worktree=local&path=flow.mjs",
            )
            .expect("source"),
            rift_protocol::context::ResolverInputs::new(Vec::new()).expect("inputs"),
        )
        .expect("context");
        let selected = |name| {
            let request: SymbolCandidatesParams = serde_json::from_value(serde_json::json!({
                "fqdn": format!("rift://symbol/javascript/flow#{name}")
            }))
            .expect("request");
            let catalog = index
                .symbol_candidates(&request)
                .expect("catalog")
                .in_local_context(&context)
                .expect("contextual catalog");
            let source = catalog
                .contributions()
                .next()
                .expect("source")
                .source()
                .uri
                .clone();
            (request, source)
        };
        let (entry, from) = selected("entry");
        let (_, to) = selected("finish");
        let publication = index
            .occurrence_publication(
                &context,
                &entry,
                &[TraversalDirection::Out],
                &crate::ProviderClaims::default(),
            )
            .expect("publication");
        let edges = index
            .occurrence_read(
                &publication,
                &context,
                &rift_provider::OccurrenceSelection {
                    symbol: entry,
                    direction: TraversalDirection::Out,
                    providers: BTreeSet::new(),
                    kinds: BTreeSet::new(),
                },
            )
            .expect("read")
            .expect("edges");
        assert!(edges.candidates[0].records.iter().any(|record| {
            record.target.symbol.as_str() == "rift://symbol/javascript/flow#middle"
        }));

        let mut evidence = OccurrenceFlowEvidence::new(&index, &context).expect("flow evidence");
        let starts = evidence.source_visits(&from).expect("source start");
        let ends = evidence.source_visits(&to).expect("source end");
        let walked = traversal::walk(
            starts,
            &FlowEnd {
                candidates: ends.into_iter().map(|visit| visit.candidate).collect(),
                source: Some(to),
                external: std::collections::BTreeSet::new(),
                by_name: false,
            },
            &mut evidence,
            FlowWalkLimits {
                flows_max: 10,
                skip: 0,
            },
            &FlowFilter::outgoing(),
            None,
        )
        .expect("flow");
        assert!(!walked.flows.is_empty());
        for flow in &walked.flows {
            assert_eq!(
                flow.iter()
                    .map(|step| step.visit.symbol.as_str())
                    .collect::<Vec<_>>(),
                [
                    "rift://symbol/javascript/flow#entry",
                    "rift://symbol/javascript/flow#middle",
                    "rift://symbol/javascript/flow#finish",
                ]
            );
        }
    }

    fn build(files: &[(&str, String)]) -> (crate::WorkspaceIndex, tempfile::TempDir) {
        let root = tempfile::tempdir().expect("workspace");
        for (path, body) in files {
            std::fs::write(root.path().join(path), body).expect("source");
        }
        let index = crate::WorkspaceIndex::build(
            root.path(),
            crate::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
        )
        .expect("index");
        (index, root)
    }

    /// A query over the whole workspace whose request has ended binds no further use.
    #[test]
    fn a_cancelled_read_of_every_record_stops() {
        let (index, _root) = used_beside(1);
        let context = context_of("lib.mjs");
        assert!(
            !index
                .occurrence_records(&context)
                .expect("records")
                .is_empty()
        );
        assert!(matches!(
            index.occurrence_records_cancellable(&context, None, &|| true),
            Err(super::PublicationEnd::Cancelled)
        ));
    }

    /// Asserts that a read of one kind holds the records of that kind the whole read holds, in
    /// its order. Returns the kinds.
    fn assert_records_of_each_kind(
        index: &crate::WorkspaceIndex,
        unit: &str,
    ) -> BTreeSet<EdgeKind> {
        let context = context_of(unit);
        let whole = index.occurrence_records(&context).expect("records");
        let kinds = whole
            .iter()
            .flat_map(|record| record.kinds.iter().copied())
            .collect::<BTreeSet<_>>();
        for kind in &kinds {
            let read = index
                .occurrence_records_cancellable(&context, Some(&[*kind]), &|| false)
                .expect("records of one kind");
            let expected = whole
                .iter()
                .filter(|record| record.kinds.contains(kind))
                .cloned()
                .collect::<Vec<_>>();
            assert_eq!(read, expected, "{kind:?}");
        }
        kinds
    }

    #[test]
    fn records_of_one_kind_are_those_of_the_whole_read() {
        let (index, _root) = used_beside(2);
        let kinds = assert_records_of_each_kind(&index, "lib.mjs");
        assert!(kinds.contains(&EdgeKind::Calls), "{kinds:?}");
        assert!(kinds.len() > 2, "{kinds:?}");
    }

    /// The uses of a worktree come from its own layer and from the base.
    #[test]
    fn records_of_one_kind_are_those_of_the_whole_read_in_a_worktree() {
        let (index, _roots) = shared_flow_overlay();
        let kinds = assert_records_of_each_kind(&index, "flow.mjs");
        assert!(kinds.contains(&EdgeKind::Calls), "{kinds:?}");
    }

    /// `other` stands for a type and for a function, and the calls name the function alone. A
    /// read of the calls still holds every candidate of `other` that the whole read holds, and
    /// leaves out the uses that name no such address.
    #[test]
    fn a_read_of_the_calls_keeps_every_candidate_of_a_shared_address() {
        let source = "export type other = number;\nexport function other() {}\nexport interface Shape { side: number }\nexport function run() { other(); }\nexport function wide(value: other) {}\nexport function apart(shape: Shape) {}\n";
        let (index, _root) = build(&[("index.ts", source.to_owned())]);
        let context = context_of("index.ts");
        let whole = index.occurrence_records(&context).expect("records");
        let read = index
            .occurrence_records_cancellable(&context, Some(&[EdgeKind::Calls]), &|| false)
            .expect("records of the calls");
        let ends = |record: &StoredOccurrence| {
            let owner = record.owner.iter().map(|owner| owner.candidate.clone());
            owner
                .chain([record.target.candidate.clone()])
                .collect::<Vec<_>>()
        };
        let shared = |records: &[StoredOccurrence]| {
            let mut held = BTreeMap::<_, BTreeSet<_>>::new();
            for end in records.iter().flat_map(ends) {
                held.entry(end.owner.clone()).or_default().insert(end);
            }
            held.retain(|_, held| held.len() > 1);
            held
        };
        let several = shared(&whole);
        assert_eq!(
            several
                .keys()
                .map(SymbolAddress::as_str)
                .collect::<Vec<_>>(),
            ["rift://symbol/typescript/index#other"],
            "{whole:?}"
        );
        assert_eq!(shared(&read), several);
        let calls = |record: &StoredOccurrence| record.kinds.contains(&EdgeKind::Calls);
        let expected = whole
            .iter()
            .filter(|record| {
                let mut ends = ends(record).into_iter();
                calls(record) || ends.any(|end| several.contains_key(&end.owner))
            })
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(read, expected);
        assert!(expected.iter().any(calls), "{whole:?}");
        assert!(!expected.iter().all(calls), "{whole:?}");
        assert!(expected.len() < whole.len(), "{whole:?}");
    }

    /// Declarations and uses of each shape a read binds, and `others` files that never name
    /// them.
    fn used_beside(others: usize) -> (crate::WorkspaceIndex, tempfile::TempDir) {
        let mut files = vec![
            (
                "lib.mjs".to_owned(),
                "import { readFileSync } from 'node:fs';\nexport function target(x) { function inner() { return target(1); } readFileSync('a'); return inner(); }\nexport class Held { run() { return target(2); } }\nexport class Kept extends Held {}\ntarget(3);\n"
                    .to_owned(),
            ),
            (
                "user.mjs".to_owned(),
                "import { target, Held } from './lib.mjs';\nexport function user() { target(target(4)); return new Held().run(); }\nuser();\n"
                    .to_owned(),
            ),
        ];
        for i in 0..others {
            files.push((
                format!("other{i}.mjs"),
                format!("export function leaf{i}() {{}}\nexport function root{i}() {{ leaf{i}(); leaf{i}(); }}\nroot{i}();\n"),
            ));
        }
        let files = files
            .iter()
            .map(|(path, body)| (path.as_str(), body.clone()))
            .collect::<Vec<_>>();
        build(&files)
    }

    fn context_of(path: &str) -> LocalContext {
        LocalContext::capture(
            SourceAddress::parse(&format!(
                "rift://source?namespace=local&project=local&worktree=local&path={path}"
            ))
            .expect("source"),
            rift_protocol::context::ResolverInputs::new(Vec::new()).expect("inputs"),
        )
        .expect("context")
    }

    fn asked(symbol: &str) -> SymbolCandidatesParams {
        serde_json::from_value(serde_json::json!({
            "fqdn": format!("rift://symbol/javascript/{symbol}")
        }))
        .expect("request")
    }

    fn encoded(records: &[StoredOccurrence]) -> BTreeSet<String> {
        records
            .iter()
            .map(|record| serde_json::to_string(record).expect("record"))
            .collect()
    }

    /// The records of a publication that binds every use of the workspace through every
    /// declaration of it: what the read through the directories must equal.
    fn whole_records(
        index: &crate::WorkspaceIndex,
        context: &LocalContext,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
    ) -> BTreeSet<String> {
        let syntax = ProviderId::new(rift_syntax::SYNTAX_PROVIDER_ID).expect("provider");
        let members = index
            .record_members(&request.fqdn.language(), context)
            .expect("members");
        let mut uses = Vec::new();
        let mut repeats = BTreeMap::new();
        for row in index.static_uses() {
            let mut found = members
                .static_use(&row, context, index)
                .expect("static use");
            number_use(&mut found, row.kind, &mut repeats);
            uses.push(found);
        }
        for edge in index.occurrence_edges() {
            uses.extend(
                members
                    .edge_use(edge, &syntax, context, index)
                    .expect("edge use"),
            );
        }
        let mut publication = Publication {
            selected: index
                .selected_members(context, request)
                .expect("selection")
                .iter()
                .map(membership)
                .collect(),
            outgoing: directions.contains(&TraversalDirection::Out),
            incoming: directions.contains(&TraversalDirection::In),
            revision: index
                .own_graph()
                .publications()
                .provider(&syntax)
                .expect("syntax publication")
                .revision()
                .get(),
            records: Vec::new(),
            reached: BTreeMap::new(),
            contested: None,
            complete: true,
        };
        for found in &uses {
            publication.add(&members, found).expect("claims");
        }
        if !publication.reached.is_empty() {
            publication.contested = Some(std::mem::take(&mut publication.reached));
            for found in &uses {
                publication.add(&members, found).expect("competing claims");
            }
        }
        encoded(&publication.records)
    }

    const DIRECTIONS: [&[TraversalDirection]; 3] = [
        &[TraversalDirection::In],
        &[TraversalDirection::Out],
        &[TraversalDirection::In, TraversalDirection::Out],
    ];

    fn assert_whole(index: &crate::WorkspaceIndex, context: &LocalContext, symbols: &[&str]) {
        for symbol in symbols {
            for directions in DIRECTIONS {
                let request = asked(symbol);
                let read = index
                    .occurrence_publication(
                        context,
                        &request,
                        directions,
                        &crate::ProviderClaims::default(),
                    )
                    .expect("publication");
                assert_eq!(
                    encoded(read.records()),
                    whole_records(index, context, &request, directions),
                    "{symbol} {directions:?}"
                );
            }
        }
    }

    #[test]
    fn a_publication_holds_the_records_of_the_whole_workspace_pass() {
        let (index, _root) = used_beside(3);
        assert_whole(
            &index,
            &context_of("lib.mjs"),
            &[
                "lib#target",
                "lib#Held",
                "lib#Held.run",
                "lib#Kept",
                "lib",
                "user#user",
                "user",
                "other0#leaf0",
            ],
        );
        let (overlay, _roots) = shared_flow_overlay();
        assert_whole(
            &overlay,
            &context_of("flow.mjs"),
            &["flow#entry", "flow#middle", "flow#finish"],
        );
    }

    #[test]
    fn a_publication_binds_the_uses_of_its_symbol_and_no_other() {
        let bound = |others| {
            let (index, _root) = used_beside(others);
            reached::BOUND.with(|bound| bound.set((0, 0)));
            let read = index
                .occurrence_publication(
                    &context_of("lib.mjs"),
                    &asked("lib#target"),
                    &[TraversalDirection::In, TraversalDirection::Out],
                    &crate::ProviderClaims::default(),
                )
                .expect("publication");
            assert!(!read.records().is_empty());
            reached::BOUND.with(std::cell::Cell::get)
        };
        let few = bound(2);
        assert!(few.0 > 0 && few.1 > 0, "{few:?}");
        assert_eq!(bound(40), few);
    }

    /// The files that use a symbol state uses of other symbols too, often thousands.
    #[test]
    fn a_publication_holds_the_uses_beside_its_symbol_and_no_other() {
        let held = |others: usize| {
            let user = format!(
                "import {{ target, other }} from './lib.mjs';\ntarget();\n{}",
                "other();\n".repeat(others)
            );
            let lib = "export function target() {}\nexport function other() {}\n";
            let (index, _root) = build(&[("lib.mjs", lib.to_owned()), ("user.mjs", user)]);
            reached::HELD.with(|held| held.set(0));
            let read = index
                .occurrence_publication(
                    &context_of("lib.mjs"),
                    &asked("lib#target"),
                    &[TraversalDirection::In, TraversalDirection::Out],
                    &crate::ProviderClaims::default(),
                )
                .expect("publication");
            assert!(!read.records().is_empty());
            reached::HELD.with(std::cell::Cell::get)
        };
        let few = held(1);
        assert!(few > 0);
        assert_eq!(held(40), few);
    }

    #[test]
    fn records_at_an_address_bind_its_uses_and_no_other() {
        for direction in [TraversalDirection::Out, TraversalDirection::In] {
            let bound = |others| {
                let (index, _root) = used_beside(others);
                reached::BOUND.with(|bound| bound.set((0, 0)));
                let read = index
                    .adjacent_records(
                        &context_of("lib.mjs"),
                        &[asked("lib#target").fqdn, asked("lib#Held/run").fqdn],
                        direction,
                    )
                    .expect("records");
                assert!(!read.is_empty());
                reached::BOUND.with(std::cell::Cell::get)
            };
            let few = bound(2);
            assert!(few.0 > 0 && few.1 > 0, "{few:?}");
            assert_eq!(bound(40), few, "{direction:?}");
        }
    }

    #[test]
    fn target_records_are_the_records_that_name_the_target() {
        let (index, _root) = used_beside(3);
        let context = context_of("lib.mjs");
        let whole = index.occurrence_records(&context).expect("records");
        let targets = whole
            .iter()
            .map(|record| record.target.symbol.clone())
            .collect::<BTreeSet<_>>();
        assert!(targets.iter().any(|target| target.as_str().contains("fs")));
        for target in targets {
            let named = whole
                .iter()
                .filter(|record| record.target.symbol == target)
                .cloned()
                .collect::<Vec<_>>();
            let read = index
                .target_records(&context, std::slice::from_ref(&target))
                .expect("target records");
            assert_eq!(encoded(&read), encoded(&named), "{target}");
        }
    }

    #[test]
    fn engine_claim_spans_keep_their_project_file_coordinate() {
        let unit = SourceAddress::parse(
            "rift://source?namespace=local&project=local&worktree=local&path=caller.py",
        )
        .expect("contextual source");
        let span = rift_protocol::read::SourceUnitSpan {
            unit,
            range: rift_protocol::read::TextRange { start: 8, end: 14 },
        };
        let path = rift_core::ProjectPath::new("caller.py").expect("project path");
        assert_eq!(
            span_coordinate(
                &span,
                &LocalContext::capture(
                    span.unit.clone(),
                    rift_protocol::context::ResolverInputs::new(Vec::new()).expect("inputs")
                )
                .expect("local context")
            ),
            Some((
                SourceUnitId::for_project(&path).expect("source unit"),
                8,
                14
            ))
        );
    }
}
